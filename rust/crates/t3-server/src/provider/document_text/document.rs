//! `document()`: each format's parts in reading order — Word's main story with notes inline,
//! OpenDocument bodies, sheets, slides with notes, and EPUB chapters in spine order.

use std::collections::{HashMap, HashSet};

use super::styles::{OdfTextStyles, WordStyleVisibility};
use super::text::{
    Outline, all, child_named, children, first, has_cell_text, has_xstring_text, inline_cell,
    js_number, js_trim, normalize_number_format_id, omit_word_field_codes, paragraphs, plain_text,
    remove_notes_page_placeholders, table, text, word_note_paragraphs, word_style_outline_level,
    xstring_text,
};
use super::tree::{Child, Options, Tree, WordStyles, xml};
use super::zip::Archive;
use super::{MAX_INPUT, Part, Sink, Stop};

const MAX_EXPANDED: u64 = 32 * 1024 * 1024;

/// `NodePath.posix.normalize`.
pub fn posix_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = parts.join("/");
    if out.is_empty() {
        if absolute {
            return "/".into();
        }
        return if trailing { "./".into() } else { ".".into() };
    }
    if trailing {
        out.push('/');
    }
    if absolute { format!("/{out}") } else { out }
}

pub fn posix_join(a: &str, b: &str) -> String {
    let joined = [a, b]
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        ".".into()
    } else {
        posix_normalize(&joined)
    }
}

pub fn posix_dirname(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let bytes = path.as_bytes();
    let has_root = bytes[0] == b'/';
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    for i in (1..bytes.len()).rev() {
        if bytes[i] == b'/' {
            if !matched_slash {
                end = Some(i);
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    match end {
        None => {
            if has_root {
                "/".into()
            } else {
                ".".into()
            }
        }
        Some(1) if has_root => "//".into(),
        Some(end) => path[..end].to_owned(),
    }
}

pub fn posix_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or("").to_owned()
}

/// `NodePath.posix.resolve("/dir", target).slice(1)`.
pub fn resolve_from(dir: &str, target: &str) -> String {
    let combined = if target.starts_with('/') {
        target.to_owned()
    } else {
        format!("{dir}/{target}")
    };
    let normalized = posix_normalize(&combined);
    let trimmed = if normalized.len() > 1 {
        normalized.trim_end_matches('/')
    } else {
        normalized.as_str()
    };
    trimmed.strip_prefix('/').unwrap_or(trimmed).to_owned()
}

/// `decodeURIComponent`, failing like a `URIError`.
pub fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn is_text_part(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["xml", "rels", "xhtml", "xht", "html", "htm", "opf", "svg"]
        .iter()
        .any(|ext| lower.ends_with(&format!(".{ext}")))
}

fn decode_part(data: &[u8]) -> String {
    let encoding = match data {
        [0xff, 0xfe, ..] | [0x3c, 0x00, ..] => encoding_rs::UTF_16LE,
        [0xfe, 0xff, ..] | [0x00, 0x3c, ..] => encoding_rs::UTF_16BE,
        _ => encoding_rs::UTF_8,
    };
    encoding.decode_with_bom_removal(data).0.into_owned()
}

struct Parts {
    archive: Archive,
    files: HashMap<String, String>,
    folded: HashMap<String, String>,
    others: HashMap<String, usize>,
    expanded: u64,
    notes: Vec<String>,
    extension: String,
}

fn fold(name: &str) -> String {
    name.chars().map(|c| c.to_ascii_lowercase()).collect()
}

impl Parts {
    fn load(&mut self, index: usize) -> Result<(), Stop> {
        let entry = &self.archive.entries[index];
        if entry.uncompressed_size
            > 1024u64.max(Archive::compressed_size(entry).saturating_mul(200))
        {
            return Err(Stop::Truncation("Archive limit"));
        }
        self.expanded += entry.uncompressed_size;
        if self.expanded > MAX_EXPANDED {
            return Err(Stop::Truncation("Expanded byte limit"));
        }
        let data = self.archive.read(entry)?;
        let name = entry.name.clone();
        let text = decode_part(&data);
        let key = fold(&name);
        self.folded.entry(key).or_insert_with(|| name.clone());
        self.files.insert(name, text);
        Ok(())
    }

    fn part(&self, name: &str) -> String {
        if self.files.contains_key(name) {
            return name.to_owned();
        }
        self.folded
            .get(&fold(name))
            .cloned()
            .unwrap_or_else(|| name.to_owned())
    }

    fn has(&self, name: &str) -> bool {
        self.files.contains_key(&self.part(name))
    }

    fn skip(&mut self, name: &str) {
        self.notes.push(format!(
            "\n[Skipped document part: {name} (missing or invalid XML).]\n"
        ));
    }

    fn read_with(
        &mut self,
        name: &str,
        word_styles: WordStyles<'_>,
        odf_text_styles: Option<&mut OdfTextStyles>,
        odf_hidden_layers: Option<&mut HashSet<String>>,
        partial: bool,
    ) -> Result<Tree, Stop> {
        let source = self
            .files
            .get(&self.part(name))
            .filter(|data| !data.is_empty())
            .cloned();
        let parsed = match source {
            None => Err(Stop::Fail("Missing document part".into())),
            Some(source) => xml(
                &source,
                Options {
                    extension: &self.extension,
                    word_styles,
                    odf_text_styles,
                    odf_hidden_layers,
                    partial,
                },
            ),
        };
        match parsed {
            Ok(tree) => Ok(tree),
            Err(Stop::Truncation(kind)) => Err(Stop::Truncation(kind)),
            Err(Stop::Fail(_) | Stop::Io(_)) => {
                self.skip(name);
                Ok(Tree::empty())
            }
        }
    }

    fn read(&mut self, name: &str) -> Result<Tree, Stop> {
        self.read_with(name, WordStyles::None, None, None, false)
    }

    fn read_text(&mut self, name: &str) -> Result<Tree, Stop> {
        self.read_with(name, WordStyles::None, None, None, true)
    }

    fn part_rels(name: &str) -> String {
        posix_join(
            &posix_join(&posix_dirname(name), "_rels"),
            &format!("{}.rels", posix_basename(name)),
        )
    }

    /// `relations(name)`: internal relationships by id.
    fn relations(&mut self, name: &str) -> Result<Vec<(String, super::tree::Attrs)>, Stop> {
        let tree = self.read(name)?;
        let mut out: Vec<(String, super::tree::Attrs)> = Vec::new();
        for rel in all(&tree, 0, &["Relationship"], &[]) {
            let attrs = &tree.nodes[rel].attrs;
            if attrs.get("TargetMode") == Some("External") {
                continue;
            }
            let id = attrs.get("Id").unwrap_or("undefined").to_owned();
            match out.iter_mut().find(|(key, _)| *key == id) {
                Some(entry) => entry.1 = attrs.clone(),
                None => out.push((id, attrs.clone())),
            }
        }
        Ok(out)
    }

    fn main_part(&mut self, fallback: &str) -> Result<String, Stop> {
        if !self.has("_rels/.rels") {
            return Ok(fallback.to_owned());
        }
        let tree = self.read("_rels/.rels")?;
        let target = all(&tree, 0, &["Relationship"], &[])
            .into_iter()
            .find_map(|rel| {
                let attrs = &tree.nodes[rel].attrs;
                (attrs
                    .get("Type")
                    .is_some_and(|t| t.ends_with("/officeDocument"))
                    && attrs.get("TargetMode") != Some("External"))
                .then(|| attrs.get("Target").map(str::to_owned))
                .flatten()
            });
        let main = target.filter(|t| !t.is_empty()).map(|t| {
            let normalized = posix_normalize(&t);
            normalized
                .strip_prefix('/')
                .unwrap_or(&normalized)
                .to_owned()
        });
        Ok(match main {
            Some(main) if !main.is_empty() && self.has(&main) => main,
            _ => fallback.to_owned(),
        })
    }
}

fn end_if_cut(tree: &Tree) -> Result<(), Stop> {
    if tree.root().truncated {
        return Err(Stop::Truncation("XML node limit"));
    }
    Ok(())
}

fn text_part(out: &mut dyn Sink, text: impl Into<String>) -> Result<(), Stop> {
    out.put(Part::Text(text.into()))
}

pub fn document(path: &std::path::Path, extension: &str, out: &mut dyn Sink) -> Result<(), Stop> {
    let size = std::fs::metadata(path)
        .map_err(|e| Stop::Io(e.to_string()))?
        .len();
    if size > MAX_INPUT {
        return Err(Stop::Truncation("Input byte limit"));
    }
    if extension == ".ipynb" {
        let bytes = std::fs::read(path).map_err(|e| Stop::Io(e.to_string()))?;
        return super::notebook::notebook(&String::from_utf8_lossy(&bytes), out);
    }
    if extension == ".rtf" {
        let bytes = std::fs::read(path).map_err(|e| Stop::Io(e.to_string()))?;
        return super::rtf::rtf(&bytes, out);
    }
    let data = std::fs::read(path).map_err(|e| Stop::Io(e.to_string()))?;
    let archive = Archive::open(data)?;
    let mut parts = Parts {
        archive,
        files: HashMap::new(),
        folded: HashMap::new(),
        others: HashMap::new(),
        expanded: 0,
        notes: Vec::new(),
        extension: extension.to_owned(),
    };
    for index in 0..parts.archive.entries.len() {
        if Archive::encrypted(&parts.archive.entries[index]) {
            return Err(Stop::Fail("Encrypted archive".into()));
        }
        let name = parts.archive.entries[index].name.clone();
        if is_text_part(&name) {
            parts.load(index)?;
        } else if extension == ".epub" {
            parts.others.insert(name, index);
        }
    }
    match extension {
        ".docx" => docx(&mut parts, out)?,
        ".odt" | ".ods" | ".odp" => odf(&mut parts, extension, out)?,
        ".xlsx" => xlsx(&mut parts, out)?,
        ".pptx" => pptx(&mut parts, out)?,
        ".epub" => {
            if !epub(&mut parts, out)? {
                return Ok(());
            }
        }
        _ => return Err(Stop::Fail("Unsupported document".into())),
    }
    for note in std::mem::take(&mut parts.notes) {
        text_part(out, note)?;
    }
    Ok(())
}

fn docx(parts: &mut Parts, out: &mut dyn Sink) -> Result<(), Stop> {
    let main = parts.main_part("word/document.xml")?;
    let rels = Parts::part_rels(&main);
    let main_relations: Vec<super::tree::Attrs> = if parts.has(&rels) {
        let tree = parts.read(&rels)?;
        all(&tree, 0, &["Relationship"], &[])
            .into_iter()
            .map(|rel| tree.nodes[rel].attrs.clone())
            .collect()
    } else {
        Vec::new()
    };
    let relation_target = |kind: &str| -> Option<String> {
        main_relations
            .iter()
            .find(|rel| {
                rel.get("Type")
                    .is_some_and(|t| t.ends_with(&format!("/{kind}")))
                    && rel.get("TargetMode") != Some("External")
            })
            .and_then(|rel| rel.get("Target").map(str::to_owned))
    };
    let dir = format!("/{}", posix_dirname(&main));
    let styles_target = relation_target("styles")
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "styles.xml".into());
    let styles_path = resolve_from(&dir, &styles_target);
    let styles = if parts.has(&styles_path) {
        Some(parts.read_with(&styles_path, WordStyles::Definitions, None, None, false)?)
    } else {
        None
    };
    let mut visibility = styles.as_ref().and_then(WordStyleVisibility::new);
    let mut doc = match visibility.as_mut() {
        Some(v) => parts.read_with(&main, WordStyles::Hidden(v), None, None, true)?,
        None => parts.read_text(&main)?,
    };
    omit_word_field_codes(&mut doc, 0);
    let mut notes_cut = false;
    for kind in ["footnote", "endnote"] {
        let Some(target) = relation_target(&format!("{kind}s")) else {
            continue;
        };
        let note_path = resolve_from(&dir, &target);
        if note_path.is_empty() || !parts.has(&note_path) {
            continue;
        }
        let mut notes = match visibility.as_mut() {
            Some(v) => parts.read_with(&note_path, WordStyles::Hidden(v), None, None, true)?,
            None => parts.read_text(&note_path)?,
        };
        notes_cut = notes_cut || notes.root().truncated;
        let mut bodies: HashMap<String, String> = HashMap::new();
        for note in all(&notes.clone(), 0, &[kind], &[]) {
            omit_word_field_codes(&mut notes, note);
            let mut paragraphs_of_note = Vec::new();
            word_note_paragraphs(&notes, note, &mut paragraphs_of_note);
            let mut texts = Vec::new();
            for paragraph in paragraphs_of_note {
                texts.push(plain_text(&notes, paragraph)?);
            }
            let body = js_trim(&texts.join("\n")).to_owned();
            if let Some(id) = notes.nodes[note].attrs.get("id")
                && !body.is_empty()
            {
                bodies.insert(id.to_owned(), body);
            }
        }
        for reference in all(&doc, 0, &[&format!("{kind}Reference")], &[]) {
            let id = doc.nodes[reference]
                .attrs
                .get("id")
                .unwrap_or("")
                .to_owned();
            if let Some(body) = bodies.get(&id) {
                doc.nodes[reference].children = vec![Child::Text(format!("[Note: {body}]"))];
            }
        }
    }
    if let Some(styles) = &styles {
        let mut outlines: HashMap<String, Outline> = HashMap::new();
        let mut headings: HashMap<String, String> = HashMap::new();
        for style in all(styles, 0, &["style"], &[]) {
            let node = &styles.nodes[style];
            let Some(id) = node.attrs.get("styleId").filter(|id| !id.is_empty()) else {
                continue;
            };
            if node.attrs.get("type").unwrap_or("paragraph") != "paragraph" {
                continue;
            }
            let properties = children(styles, style);
            let based = properties
                .iter()
                .find(|c| styles.nodes[**c].name == "basedOn")
                .and_then(|c| styles.nodes[*c].attrs.get("val").map(str::to_owned));
            match (node.word_outline_heading_level, based) {
                (Some(level), _) => {
                    outlines.insert(id.to_owned(), Outline::Level(level));
                }
                (None, Some(based)) => {
                    outlines.insert(id.to_owned(), Outline::Based(based));
                }
                _ => {}
            }
            let name = properties
                .iter()
                .find(|c| styles.nodes[**c].name == "name")
                .and_then(|c| styles.nodes[*c].attrs.get("val"));
            if let Some(name) = name
                && name.len() == 9
                && name
                    .get(..8)
                    .is_some_and(|p| p.eq_ignore_ascii_case("heading "))
                && let Some(level) = name[8..].chars().next().filter(|c| ('1'..='6').contains(c))
                && id != format!("Heading{level}")
            {
                headings.insert(id.to_owned(), format!("Heading{level}"));
            }
        }
        if !outlines.is_empty() || !headings.is_empty() {
            for p_style in all(&doc, 0, &["pStyle"], &["pPrChange"]) {
                let id = doc.nodes[p_style].attrs.get("val").unwrap_or("").to_owned();
                if let Some(outline) = word_style_outline_level(&mut outlines, &id) {
                    doc.nodes[p_style].word_outline_heading_level = Some(outline);
                } else if let Some(heading) = headings.get(&id) {
                    doc.nodes[p_style].attrs.set("val", heading);
                }
            }
        }
    }
    paragraphs(&doc, 0, out)?;
    end_if_cut(&doc)?;
    if notes_cut {
        return Err(Stop::Truncation("XML node limit"));
    }
    Ok(())
}

fn odf(parts: &mut Parts, extension: &str, out: &mut dyn Sink) -> Result<(), Stop> {
    let mut text_styles: Option<OdfTextStyles> = (extension == ".odt").then(OdfTextStyles::default);
    if let Some(styles) = text_styles.as_mut()
        && let Some(source) = parts.files.get(&parts.part("styles.xml")).cloned()
        && xml(
            &source,
            Options {
                extension,
                word_styles: WordStyles::None,
                odf_text_styles: Some(styles),
                odf_hidden_layers: None,
                partial: false,
            },
        )
        .is_err()
    {
        *styles = OdfTextStyles::default();
    }
    let mut layers: Option<HashSet<String>> = (extension == ".odp").then(HashSet::new);
    if let Some(hidden) = layers.as_mut()
        && let Some(source) = parts.files.get(&parts.part("styles.xml")).cloned()
        && xml(
            &source,
            Options {
                extension,
                word_styles: WordStyles::None,
                odf_text_styles: None,
                odf_hidden_layers: Some(hidden),
                partial: false,
            },
        )
        .is_err()
    {
        hidden.clear();
    }
    let mut content = parts.read_with(
        "content.xml",
        WordStyles::None,
        text_styles.as_mut(),
        layers.as_mut(),
        true,
    )?;
    if extension == ".odt" {
        let body = children(&content, 0).first().and_then(|document| {
            children(&content, *document)
                .into_iter()
                .find(|c| content.nodes[*c].name == "body")
        });
        paragraphs(&content, body.unwrap_or(0), out)?;
    } else {
        let mut index = 0;
        let names: &[&str] = if extension == ".ods" {
            &["table"]
        } else {
            &["page"]
        };
        for part in all(&content, 0, names, &[]) {
            if extension == ".ods" {
                let name = content.nodes[part]
                    .attrs
                    .get("name")
                    .filter(|n| !js_trim(n).is_empty())
                    .unwrap_or("Untitled");
                text_part(out, format!("\n\n## Sheet: {name}\n"))?;
                table(&content, part, out)?;
                continue;
            }
            index += 1;
            text_part(out, format!("\n\n## Slide {index}\n"))?;
            for field in all(&content, part, &["page-number"], &[]) {
                if content.joined_equals(field, "<number>") {
                    content.nodes[field].children = vec![Child::Text(index.to_string())];
                }
            }
            let notes = children(&content, part)
                .into_iter()
                .find(|c| content.nodes[*c].name == "notes");
            let saved = content.nodes[part].children.clone();
            if let Some(notes) = notes {
                content.nodes[part]
                    .children
                    .retain(|c| !matches!(c, Child::Node(id) if *id == notes));
            }
            paragraphs(&content, part, out)?;
            content.nodes[part].children = saved;
            if let Some(notes) = notes
                && has_cell_text(&content, notes)
            {
                text_part(out, "\nNotes:\n")?;
                paragraphs(&content, notes, out)?;
            }
        }
    }
    end_if_cut(&content)
}

fn column_number(letters: &str) -> f64 {
    letters
        .chars()
        .fold(0.0, |n, c| n * 26.0 + f64::from(c as u32 - 64))
        - 1.0
}

fn xlsx(parts: &mut Parts, out: &mut dyn Sink) -> Result<(), Stop> {
    let workbook_path = parts.main_part("xl/workbook.xml")?;
    let workbook_dir = format!("/{}", posix_dirname(&workbook_path));
    let workbook = parts.read(&workbook_path)?;
    let rels = parts.relations(&Parts::part_rels(&workbook_path))?;
    let workbook_part_path = |part: &str| -> String {
        let target = rels
            .iter()
            .find(|(_, rel)| {
                rel.get("Type")
                    .is_some_and(|t| t.ends_with(&format!("/{part}")))
            })
            .and_then(|(_, rel)| rel.get("Target").map(str::to_owned))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("{part}.xml"));
        resolve_from(&workbook_dir, &target)
    };
    let is_true = |value: Option<&str>| {
        matches!(
            value
                .unwrap_or("")
                .trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n')),
            "1" | "true"
        )
    };
    let date_system = if is_true(
        first(&workbook, 0, &["workbookPr"], &[])
            .and_then(|n| workbook.nodes[n].attrs.get("date1904")),
    ) {
        "1904"
    } else {
        "1900"
    };
    let styles_path = workbook_part_path("styles");
    let styles = if parts.has(&styles_path) {
        Some(parts.read(&styles_path)?)
    } else {
        None
    };
    let mut custom_formats: Vec<(Option<String>, Option<String>)> = Vec::new();
    let mut formats: Vec<Option<String>> = Vec::new();
    if let Some(styles) = &styles {
        for node in all(styles, 0, &["numFmt"], &["dxfs", "dxf"]) {
            let id = normalize_number_format_id(styles.nodes[node].attrs.get("numFmtId"));
            let code = styles.nodes[node]
                .attrs
                .get("formatCode")
                .map(str::to_owned);
            match custom_formats.iter_mut().find(|(key, _)| *key == id) {
                Some(entry) => entry.1 = code,
                None => custom_formats.push((id, code)),
            }
        }
        if let Some(cell_formats) = first(styles, 0, &["cellXfs"], &[]) {
            formats = children(styles, cell_formats)
                .into_iter()
                .map(|n| normalize_number_format_id(styles.nodes[n].attrs.get("numFmtId")))
                .collect();
        }
    }
    let shared_path = workbook_part_path("sharedStrings");
    let shared = if parts.has(&shared_path) {
        Some(parts.read_text(&shared_path)?)
    } else {
        None
    };
    let strings: Vec<usize> = shared
        .as_ref()
        .map(|s| all(s, 0, &["si"], &[]))
        .unwrap_or_default();
    let populated_strings: Vec<bool> = match &shared {
        Some(s) => strings.iter().map(|si| has_xstring_text(s, *si)).collect(),
        None => Vec::new(),
    };
    let string_index = |raw: &str| -> Option<usize> {
        let n = js_number(raw);
        (n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n < strings.len() as f64)
            .then_some(n as usize)
    };
    for sheet in all(&workbook, 0, &["sheet"], &[]) {
        let sheet_name = match workbook.nodes[sheet].attrs.get("name") {
            None => "undefined".to_owned(),
            Some("") => String::new(),
            Some(name) => super::text::decode_xstring(name),
        };
        text_part(out, format!("\n## Sheet: {sheet_name}\n"))?;
        let attrs = &workbook.nodes[sheet].attrs;
        let id = attrs
            .get("r:id")
            .or_else(|| attrs.get("id"))
            .unwrap_or("undefined");
        let target = rels
            .iter()
            .find(|(key, _)| key == id)
            .and_then(|(_, rel)| rel.get("Target").map(str::to_owned))
            .filter(|t| !t.is_empty());
        let Some(target) = target else {
            parts.skip(&format!("sheet relationship {sheet_name}"));
            continue;
        };
        let worksheet = parts.read_text(&resolve_from(&workbook_dir, &target))?;
        let column_limit = 512usize;
        let mut column_styles: Vec<Option<String>> = Vec::new();
        let root_sheet = child_named(&worksheet, Some(0), "worksheet");
        for group in super::text::worksheet_column_children(&worksheet, root_sheet, "cols") {
            for col in super::text::worksheet_column_children(&worksheet, Some(group), "col") {
                let attrs = &worksheet.nodes[col].attrs;
                let Some(style) = attrs.get("style") else {
                    continue;
                };
                let min = js_number(attrs.get("min").unwrap_or("x"));
                let max = js_number(attrs.get("max").unwrap_or("x"));
                let min = if attrs.get("min").is_none() {
                    f64::NAN
                } else {
                    min
                };
                let max = if attrs.get("max").is_none() {
                    f64::NAN
                } else {
                    max
                };
                if min.fract() != 0.0
                    || max.fract() != 0.0
                    || !min.is_finite()
                    || !max.is_finite()
                    || min < 1.0
                    || max < min
                {
                    continue;
                }
                let upper = max.min(column_limit as f64) as usize;
                let mut column = min as usize - 1;
                while column < upper {
                    if column_styles.len() <= column {
                        column_styles.resize(column + 1, None);
                    }
                    column_styles[column] = Some(style.to_owned());
                    column += 1;
                }
            }
        }
        let v_raw = |cell: usize| -> (Option<usize>, Option<String>) {
            let value = first(&worksheet, cell, &["v"], &[]);
            let raw = value.and_then(|v| {
                worksheet.nodes[v].children.iter().find_map(|c| match c {
                    Child::Text(text) => Some(text.clone()),
                    Child::Node(_) => None,
                })
            });
            (value, raw)
        };
        let populated = |cell: usize| -> Result<bool, Stop> {
            let attrs = &worksheet.nodes[cell].attrs;
            let (value, raw) = v_raw(cell);
            match attrs.get("t") {
                Some("s") => {
                    let raw = raw
                        .map(|r| js_trim(&r).to_owned())
                        .filter(|r| !r.is_empty());
                    let Some(raw) = raw else {
                        return Ok(false);
                    };
                    if shared.as_ref().is_some_and(|s| s.root().truncated)
                        && js_number(&raw) >= strings.len() as f64
                    {
                        return Err(Stop::Truncation("XML node limit"));
                    }
                    Ok(string_index(&raw).is_some_and(|i| populated_strings[i]))
                }
                Some("inlineStr") => Ok(has_xstring_text(&worksheet, cell)),
                _ => {
                    if value.is_some_and(|v| has_xstring_text(&worksheet, v)) {
                        return Ok(true);
                    }
                    Ok(all(&worksheet, cell, &["f"], &[])
                        .into_iter()
                        .any(|f| has_cell_text(&worksheet, f)))
                }
            }
        };
        let mut row_count = 0;
        for row in all(&worksheet, 0, &["row"], &[]) {
            let row_attrs = &worksheet.nodes[row].attrs;
            let row_style = if is_true(row_attrs.get("customFormat")) {
                Some(row_attrs.get("s").unwrap_or("0").to_owned())
            } else {
                None
            };
            let mut cells: Vec<Option<usize>> = Vec::new();
            let mut next_column = 0.0;
            let mut columns_truncated = false;
            for cell in children(&worksheet, row) {
                if worksheet.nodes[cell].name != "c" {
                    continue;
                }
                let letters: String = worksheet.nodes[cell]
                    .attrs
                    .get("r")
                    .map(|r| r.chars().take_while(char::is_ascii_uppercase).collect())
                    .unwrap_or_default();
                let column = if letters.is_empty() {
                    next_column
                } else {
                    column_number(&letters)
                };
                next_column = column + 1.0;
                if !populated(cell)? {
                    continue;
                }
                if column >= column_limit as f64 {
                    columns_truncated = true;
                    continue;
                }
                let column = column as usize;
                if cells.len() <= column {
                    cells.resize(column + 1, None);
                }
                cells[column] = Some(cell);
            }
            if cells.is_empty() && !columns_truncated {
                continue;
            }
            row_count += 1;
            if row_count > 10_000 {
                return Err(Stop::Truncation("Row limit"));
            }
            for (column, cell) in cells.iter().enumerate() {
                if column > 0 {
                    text_part(out, "\t")?;
                }
                let Some(cell) = *cell else {
                    continue;
                };
                let attrs = &worksheet.nodes[cell].attrs;
                let (value, raw) = v_raw(cell);
                let raw = raw.unwrap_or_default();
                let kind = attrs.get("t");
                if kind == Some("s") {
                    if let (Some(shared), Some(index)) = (&shared, string_index(&raw)) {
                        let mut values = Vec::new();
                        xstring_text(shared, strings[index], &mut values);
                        inline_cell(out, values)?;
                    }
                } else if kind == Some("inlineStr") {
                    let mut values = Vec::new();
                    xstring_text(&worksheet, cell, &mut values);
                    inline_cell(out, values)?;
                } else if kind == Some("b") && matches!(js_trim(&raw), "0" | "1") {
                    inline_cell(
                        out,
                        vec![if js_trim(&raw) == "1" {
                            "true".into()
                        } else {
                            "false".into()
                        }],
                    )?;
                } else {
                    if let Some(value) = value.filter(|v| has_xstring_text(&worksheet, *v)) {
                        let mut values = Vec::new();
                        xstring_text(&worksheet, value, &mut values);
                        inline_cell(out, values)?;
                    } else {
                        for formula in all(&worksheet, cell, &["f"], &[]) {
                            out.put(Part::CellStart)?;
                            text(&worksheet, formula, out)?;
                            out.put(Part::CellEnd)?;
                        }
                    }
                    let style = attrs
                        .get("s")
                        .map(str::to_owned)
                        .or_else(|| row_style.clone())
                        .or_else(|| column_styles.get(column).cloned().flatten())
                        .unwrap_or_else(|| "0".into());
                    let style_index = js_number(&style);
                    let format_id = (style_index.is_finite()
                        && style_index >= 0.0
                        && style_index.fract() == 0.0)
                        .then(|| formats.get(style_index as usize).cloned().flatten())
                        .flatten();
                    let format = format_id.as_ref().and_then(|id| {
                        custom_formats
                            .iter()
                            .find(|(key, _)| key.as_deref() == Some(id.as_str()))
                            .and_then(|(_, code)| code.clone())
                    });
                    if matches!(kind, None | Some("n"))
                        && !js_trim(&raw).is_empty()
                        && let Some(format_id) =
                            format_id.as_ref().filter(|id| !id.is_empty() && *id != "0")
                        && format
                            .as_ref()
                            .is_none_or(|f| f.to_lowercase() != "general")
                    {
                        let shown = match format.as_deref() {
                            Some(f) if !f.is_empty() => format!("; format={f}"),
                            _ => String::new(),
                        };
                        text_part(
                            out,
                            format!(
                                " [Excel numFmtId={format_id}{shown}; date system {date_system}]"
                            ),
                        )?;
                    }
                }
            }
            text_part(out, "\n")?;
            if columns_truncated {
                return Err(Stop::Truncation("Column limit"));
            }
        }
        end_if_cut(&worksheet)?;
    }
    Ok(())
}

fn slide_relationship_id(
    attrs: &super::tree::Attrs,
    inherited: &super::tree::Attrs,
) -> Option<String> {
    for (name, value) in &attrs.0 {
        let Some(prefix) = name.strip_suffix(":id") else {
            continue;
        };
        let binding = format!("xmlns:{prefix}");
        let namespace = attrs.get(&binding).or_else(|| inherited.get(&binding));
        if matches!(
            namespace,
            Some(
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
                    | "http://purl.oclc.org/ooxml/officeDocument/relationships"
            )
        ) {
            return Some(value.clone());
        }
    }
    attrs
        .get("r:id")
        .or_else(|| attrs.get("id"))
        .map(str::to_owned)
}

fn first_slide_number(value: Option<&str>) -> i64 {
    let Some(value) = value else {
        return 1;
    };
    let trimmed = value.trim_matches(|c| matches!(c, '\t' | '\n' | '\r' | ' '));
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return 1;
    }
    let number = js_number(trimmed);
    if (-2_147_483_648.0..=2_147_483_647.0).contains(&number) {
        number as i64
    } else {
        1
    }
}

fn pptx(parts: &mut Parts, out: &mut dyn Sink) -> Result<(), Stop> {
    let presentation_path = parts.main_part("ppt/presentation.xml")?;
    let presentation_dir = format!("/{}", posix_dirname(&presentation_path));
    let rels = parts.relations(&Parts::part_rels(&presentation_path))?;
    let tree = parts.read(&presentation_path)?;
    let presentation = children(&tree, 0).first().copied();
    let slide_list = presentation.and_then(|p| {
        children(&tree, p)
            .into_iter()
            .find(|c| tree.nodes[*c].name == "sldIdLst")
    });
    let mut inherited = presentation
        .map(|p| tree.nodes[p].attrs.clone())
        .unwrap_or_default();
    if let Some(list) = slide_list {
        for (key, value) in &tree.nodes[list].attrs.0 {
            inherited.set(key, value);
        }
    }
    let offset =
        first_slide_number(presentation.and_then(|p| tree.nodes[p].attrs.get("firstSlideNum"))) - 1;
    let mut index: i64 = 0;
    let slides: Vec<usize> = slide_list
        .map(|list| {
            children(&tree, list)
                .into_iter()
                .filter(|c| tree.nodes[*c].name == "sldId")
                .collect()
        })
        .unwrap_or_default();
    for slide in slides {
        index += 1;
        text_part(out, format!("\n\n## Slide {index}\n"))?;
        let id = slide_relationship_id(&tree.nodes[slide].attrs, &inherited)
            .unwrap_or_else(|| "undefined".into());
        let target = rels
            .iter()
            .find(|(key, _)| *key == id)
            .and_then(|(_, rel)| rel.get("Target").map(str::to_owned))
            .filter(|t| !t.is_empty());
        let Some(target) = target else {
            parts.skip(&format!("slide relationship {index}"));
            continue;
        };
        let name = resolve_from(&presentation_dir, &target);
        let mut slide_part = parts.read_text(&name)?;
        for field in all(&slide_part, 0, &["fld"], &[]) {
            if slide_part.nodes[field].attrs.get("type") != Some("slidenum") {
                continue;
            }
            for run in children(&slide_part, field) {
                if slide_part.nodes[run].name == "t" && slide_part.joined_equals(run, "<number>") {
                    slide_part.nodes[run].children =
                        vec![Child::Text((index + offset).to_string())];
                }
            }
        }
        paragraphs(&slide_part, 0, out)?;
        end_if_cut(&slide_part)?;
        let slide_rels = Parts::part_rels(&name);
        if !parts.has(&slide_rels) {
            continue;
        }
        let rels_tree = parts.read(&slide_rels)?;
        for rel in all(&rels_tree, 0, &["Relationship"], &[]) {
            let attrs = &rels_tree.nodes[rel].attrs;
            let target = attrs.get("Target").filter(|t| !t.is_empty());
            if !attrs
                .get("Type")
                .is_some_and(|t| t.ends_with("/notesSlide"))
                || attrs.get("TargetMode") == Some("External")
                || target.is_none()
            {
                continue;
            }
            let notes_name =
                resolve_from(&format!("/{}", posix_dirname(&name)), target.unwrap_or(""));
            let mut notes_page = parts.read(&notes_name)?;
            remove_notes_page_placeholders(&mut notes_page, 0);
            if !has_cell_text(&notes_page, 0) {
                continue;
            }
            text_part(out, "Notes:\n")?;
            paragraphs(&notes_page, 0, out)?;
        }
    }
    Ok(())
}

/// Returns `false` when the package is missing and the notes were already written.
fn epub(parts: &mut Parts, out: &mut dyn Sink) -> Result<bool, Stop> {
    let container = parts.read("META-INF/container.xml")?;
    let rootfile_attrs =
        first(&container, 0, &["rootfile"], &[]).map(|r| container.nodes[r].attrs.clone());
    let Some(mut rootfile) = rootfile_attrs
        .as_ref()
        .and_then(|a| a.get("full-path").map(str::to_owned))
        .filter(|r| !r.is_empty())
    else {
        if parts.notes.is_empty() {
            parts.skip("EPUB package");
        }
        for note in std::mem::take(&mut parts.notes) {
            text_part(out, note)?;
        }
        return Ok(false);
    };
    let media_type = rootfile_attrs
        .as_ref()
        .and_then(|a| a.get("media-type"))
        .map(|m| js_trim(m).to_lowercase());
    let lazy_package = |parts: &Parts, name: &str| {
        media_type
            .as_deref()
            .is_none_or(|m| m.is_empty() || m == "application/oebps-package+xml")
            && parts.others.contains_key(name)
    };
    if let Some(decoded) = decode_uri_component(&rootfile) {
        if parts.files.contains_key(&decoded) || lazy_package(parts, &decoded) {
            rootfile = decoded;
        } else if !parts.has(&rootfile) && !lazy_package(parts, &rootfile) {
            let normalized = posix_normalize(&decoded);
            if parts.files.contains_key(&normalized) || lazy_package(parts, &normalized) {
                rootfile = normalized;
            }
        }
    }
    if lazy_package(parts, &rootfile) {
        load_lazy(parts, &rootfile)?;
    }
    let package = parts.read(&rootfile)?;
    let mut items: Vec<(String, super::tree::Attrs)> = Vec::new();
    for item in all(&package, 0, &["item"], &[]) {
        let attrs = package.nodes[item].attrs.clone();
        let id = attrs.get("id").unwrap_or("undefined").to_owned();
        match items.iter_mut().find(|(key, _)| *key == id) {
            Some(entry) => entry.1 = attrs,
            None => items.push((id, attrs)),
        }
    }
    let item = |id: Option<&str>| {
        let id = id.unwrap_or("undefined");
        items
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, attrs)| attrs.clone())
    };
    let mut index = 0;
    for reference in all(&package, 0, &["itemref"], &[]) {
        index += 1;
        text_part(out, format!("\n\n## Chapter {index}\n"))?;
        let mut source = item(package.nodes[reference].attrs.get("idref"));
        let mut seen: HashSet<String> = HashSet::new();
        let mut is_text_document = false;
        while let Some(current) = source.clone() {
            let mime = current.get("media-type").map(|m| js_trim(m).to_lowercase());
            is_text_document = matches!(
                mime.as_deref(),
                Some("application/xhtml+xml" | "image/svg+xml")
            );
            let fallback = current
                .get("fallback")
                .filter(|f| !f.is_empty())
                .map(str::to_owned);
            let href = current.get("href").filter(|h| !h.is_empty());
            let Some(fallback) = fallback else {
                break;
            };
            if href.is_some() && (mime.as_deref().is_none_or(str::is_empty) || is_text_document) {
                break;
            }
            if !seen.insert(fallback.clone()) {
                source = None;
                break;
            }
            source = item(Some(&fallback));
        }
        let Some(href) = source
            .as_ref()
            .and_then(|s| s.get("href").map(str::to_owned))
            .filter(|h| !h.is_empty())
        else {
            parts.skip(&format!("chapter {index}"));
            continue;
        };
        let path_part = href.split(['?', '#']).next().unwrap_or("");
        let Some(decoded) = decode_uri_component(path_part) else {
            parts.skip(&format!("chapter {index}"));
            continue;
        };
        let name = posix_normalize(&posix_join(&posix_dirname(&rootfile), &decoded));
        if is_text_document {
            load_lazy(parts, &name)?;
        }
        let chapter = parts.read_text(&name)?;
        paragraphs(&chapter, 0, out)?;
        end_if_cut(&chapter)?;
    }
    Ok(true)
}

fn load_lazy(parts: &mut Parts, name: &str) -> Result<(), Stop> {
    if let Some(index) = parts.others.remove(name) {
        parts.load(index)?;
    }
    Ok(())
}
