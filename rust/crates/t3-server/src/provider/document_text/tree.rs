//! The document tree `documentTextWorker.ts` builds while it reads a part (`xml()`): local
//! element names, attributes under both their qualified and local names, and the visibility,
//! table-merge and markup-compatibility decisions it makes as each element closes.

use std::collections::{HashMap, HashSet};

use super::Stop;
use super::sax;
use super::styles::{OdfTextStyles, WordStyleVisibility, odf_text_style_hidden};
use super::text::{children, repeat_count, retain_compatibility_fallback, word_vanish};

pub const PRESENTATIONML: &[&str] = &[
    "http://schemas.openxmlformats.org/presentationml/2006/main",
    "http://purl.oclc.org/ooxml/presentationml/main",
];
pub const SPREADSHEETML: &[&str] = &[
    "http://schemas.openxmlformats.org/spreadsheetml/2006/main",
    "http://purl.oclc.org/ooxml/spreadsheetml/main",
];
pub const WORDPROCESSINGML: &[&str] = &[
    "http://schemas.openxmlformats.org/wordprocessingml/2006/main",
    "http://purl.oclc.org/ooxml/wordprocessingml/main",
];
const WORD_DRAWING: &[&str] = &[
    "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing",
    "http://purl.oclc.org/ooxml/drawingml/wordprocessingDrawing",
];
const WORD_STYLE_ELEMENTS: &[&str] = &[
    "styles",
    "docDefaults",
    "rPrDefault",
    "style",
    "basedOn",
    "p",
    "pPr",
    "pStyle",
    "rPr",
    "rStyle",
    "vanish",
];
const WORD_STYLE_ATTRIBUTES: &[&str] = &["val", "type", "styleId", "default"];
const PPTX_DRAWING_PROPERTIES: &[(&str, &str)] = &[
    ("sp", "nvSpPr"),
    ("grpSp", "nvGrpSpPr"),
    ("pic", "nvPicPr"),
    ("graphicFrame", "nvGraphicFramePr"),
    ("cxnSp", "nvCxnSpPr"),
];
pub const MARKUP_COMPATIBILITY_NS: &str =
    "http://schemas.openxmlformats.org/markup-compatibility/2006";
const EPUB_OPS_NS: &str = "http://www.idpf.org/2007/ops";
const MATHML_NS: &str = "http://www.w3.org/1998/Math/MathML";
const SVG_NS: &str = "http://www.w3.org/2000/svg";
pub const ODF_DRAW_NS: &str = "urn:oasis:names:tc:opendocument:xmlns:drawing:1.0";
const ODF_DRAW_OOO_NS: &str = "http://openoffice.org/2010/draw";
const ODF_PRESENTATION_NS: &str = "urn:oasis:names:tc:opendocument:xmlns:presentation:1.0";
pub const ODF_STYLE_NS: &str = "urn:oasis:names:tc:opendocument:xmlns:style:1.0";
pub const ODF_TEXT_NS: &str = "urn:oasis:names:tc:opendocument:xmlns:text:1.0";
const ODP_NOTES_PLACEHOLDERS: &[&str] = &["page", "page-number", "date-time", "header", "footer"];

/// `HIDDEN`: parts the document never displays.
pub const HIDDEN: &[&str] = &[
    "head",
    "script",
    "style",
    "binary-data",
    "rPh",
    "delText",
    "moveFrom",
    "instrText",
    "delInstrText",
    "tracked-changes",
    "pPr",
    "positionH",
    "positionV",
    "sizeRelH",
    "sizeRelV",
    "fldData",
    "table-of-content-source",
    "illustration-index-source",
    "table-index-source",
    "object-index-source",
    "user-index-source",
    "alphabetical-index-source",
    "bibliography-source",
];

pub fn hidden(name: &str) -> bool {
    HIDDEN.contains(&name)
}

const PARTIAL_DROPPED: &[&str] = &[
    "p",
    "h",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "si",
    "row",
    "tr",
    "table-row",
    "footnote",
    "endnote",
];

/// A JS object's string keys: insertion order, a later assignment replaces in place.
#[derive(Clone, Default, Debug)]
pub struct Attrs(pub Vec<(String, String)>);

impl Attrs {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    pub fn has(&self, key: &str) -> bool {
        self.0.iter().any(|(name, _)| name == key)
    }

    pub fn set(&mut self, key: &str, value: &str) {
        match self.0.iter_mut().find(|(name, _)| name == key) {
            Some(entry) => entry.1 = value.to_owned(),
            None => self.0.push((key.to_owned(), value.to_owned())),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Child {
    Text(String),
    Node(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum XlsxNs {
    #[default]
    Unset,
    Null,
    Spreadsheet,
    MarkupCompatibility,
    Other,
}

#[derive(Clone, Default, Debug)]
pub struct Node {
    pub name: String,
    pub tag_name: String,
    pub attrs: Attrs,
    pub raw: Attrs,
    pub children: Vec<Child>,
    pub truncated: bool,
    pub image_description: Option<String>,
    pub pptx_hidden: bool,
    pub docx_hidden: bool,
    pub docx_hidden_content: bool,
    pub space_count: Option<u64>,
    pub word_outline_heading_level: Option<i64>,
    pub word_merge_covered: bool,
    pub word_horizontal_merge: Option<String>,
    pub word_style_attrs: Option<Attrs>,
    pub has_text: bool,
    pub has_text_choice: bool,
    pub markup_compatibility: bool,
    pub xlsx_namespace: XlsxNs,
    /// `xlsxColumnAlternateContent`: `Some(None)` before a branch is chosen.
    pub xlsx_column_alternate_content: Option<Option<usize>>,
    pub has_selected_choice: bool,
    pub epub_table: bool,
    pub mathml_first_child_seen: Option<bool>,
    pub epub_block: bool,
    pub odf_inline_paragraphs: bool,
    pub odf_floating: bool,
    pub odf_paragraph_hidden: Option<bool>,
    pub odf_style_hidden: Option<bool>,
    pub odf_span_hidden: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct Tree {
    pub nodes: Vec<Node>,
}

impl Tree {
    pub fn empty() -> Self {
        Self {
            nodes: vec![Node {
                name: "root".into(),
                ..Node::default()
            }],
        }
    }

    pub fn root(&self) -> &Node {
        &self.nodes[0]
    }

    pub fn add(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    /// Strings in a node's children, joined (`children.filter(string).join("")`).
    pub fn own_text(&self, id: usize) -> String {
        self.nodes[id]
            .children
            .iter()
            .filter_map(|child| match child {
                Child::Text(text) => Some(text.as_str()),
                Child::Node(_) => None,
            })
            .collect()
    }

    /// `node.children.join("") === value`: only strings can equal a plain value.
    pub fn joined_equals(&self, id: usize, value: &str) -> bool {
        self.nodes[id]
            .children
            .iter()
            .all(|child| matches!(child, Child::Text(_)))
            && self.own_text(id) == value
    }
}

/// `namespaceOf`: the binding in scope for a qualified name's prefix.
pub fn namespace_of<'a>(tree: &'a Tree, tag_name: &str, scope: &[usize]) -> Option<&'a str> {
    let binding = match tag_name.rfind(':') {
        None => "xmlns".to_owned(),
        Some(colon) => format!("xmlns:{}", &tag_name[..colon]),
    };
    scope
        .iter()
        .rev()
        .find_map(|id| tree.nodes[*id].attrs.get(&binding))
}

fn in_set(value: Option<&str>, set: &[&str]) -> bool {
    set.contains(&value.unwrap_or(""))
}

/// `odfAttribute`: an attribute by local name in the given namespace.
pub fn odf_attribute<'a>(
    tree: &Tree,
    attributes: &'a Attrs,
    local: &str,
    scope: &[usize],
    namespace: &str,
) -> Option<&'a str> {
    let suffix = format!(":{local}");
    attributes
        .0
        .iter()
        .find(|(name, _)| {
            name.ends_with(&suffix) && namespace_of(tree, name, scope) == Some(namespace)
        })
        .map(|(_, value)| value.as_str())
}

fn xml_space_trimmed(value: &str) -> &str {
    value.trim_matches(|c| matches!(c, '\t' | '\n' | '\r' | ' '))
}

fn odf_off_screen(value: &str) -> bool {
    matches!(xml_space_trimmed(value), "none" | "printer")
}

pub fn xml_schema_true(value: &str) -> bool {
    matches!(xml_space_trimmed(value), "true" | "1")
}

fn is_hidden_odf_field(tree: &Tree, attributes: &Attrs, scope: &[usize]) -> bool {
    xml_schema_true(odf_attribute(tree, attributes, "is-hidden", scope, ODF_TEXT_NS).unwrap_or(""))
}

fn is_hidden_odf_section(tree: &Tree, tag_name: &str, attributes: &Attrs, scope: &[usize]) -> bool {
    namespace_of(tree, tag_name, scope) == Some(ODF_TEXT_NS)
        && attributes.0.iter().any(|(name, value)| {
            name.ends_with(":display")
                && xml_space_trimmed(value) == "none"
                && namespace_of(tree, name, scope) == Some(ODF_TEXT_NS)
        })
}

fn is_xhtml_element(tree: &Tree, tag_name: &str, scope: &[usize], root: Option<&str>) -> bool {
    let namespace = namespace_of(tree, tag_name, scope);
    namespace == Some("http://www.w3.org/1999/xhtml")
        || (namespace.is_none() && !tag_name.contains(':') && root == Some("html"))
}

/// `hasImportantDisplayNone`: an inline style that hides the element over any stylesheet.
pub fn has_important_display_none(style: &str) -> bool {
    let lower = style.to_lowercase();
    if style.is_empty()
        || style.contains('\\')
        || !lower.contains("display")
        || !lower.contains("important")
    {
        return false;
    }
    static TOKENS: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(
            r#"(?iu)(?<![#@\w\x{80}-\x{10FFFF}-])url\((?![\t\n\x0c\r ]*["'])[^)]*(?:\)|$)|/\*[\s\S]*?(?:\*/|$)|"[^"]*(?:"|$)|'[^']*(?:'|$)"#,
        )
        .expect("css token pattern")
    });
    static URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)^url\([\t\n\x0c\r ]*(?:[^\s"'()]+[\t\n\x0c\r ]*)?\)$"#)
            .expect("url pattern")
    });
    let mut bad_string = false;
    let mut declarations = String::new();
    let mut last = 0;
    for found in TOKENS.find_iter(style).flatten() {
        declarations.push_str(&style[last..found.start()]);
        let token = found.as_str();
        if token.starts_with('/') {
            declarations.push(' ');
        } else if token.len() >= 3 && token[..3].eq_ignore_ascii_case("url") {
            if !URL.is_match(token) {
                bad_string = true;
            }
            declarations.push_str("url()");
        } else {
            if token.contains(['\n', '\r', '\x0c']) {
                bad_string = true;
            }
            declarations.push_str("\"\"");
        }
        last = found.end();
    }
    declarations.push_str(&style[last..]);
    if bad_string {
        return false;
    }
    let mut closers: Vec<char> = Vec::new();
    let mut parts: Vec<&str> = Vec::new();
    let mut start = 0;
    for (index, c) in declarations.char_indices() {
        match c {
            '(' => closers.push(')'),
            '[' => closers.push(']'),
            '{' => closers.push('}'),
            ')' | ']' | '}' => {
                if closers.pop() != Some(c) {
                    return false;
                }
            }
            ';' if closers.is_empty() => {
                parts.push(&declarations[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if !closers.is_empty() {
        return false;
    }
    parts.push(&declarations[start..]);
    static DECLARATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)^[\t\n\x0c\r ]*(display|all)[\t\n\x0c\r ]*:([^!]+)![\t\n\x0c\r ]*important[\t\n\x0c\r ]*$",
        )
        .expect("declaration pattern")
    });
    let mut hidden = false;
    for declaration in parts {
        let Some(found) = DECLARATION.captures(declaration) else {
            continue;
        };
        let value = &found[2];
        if super::text::js_trim(value).is_empty() {
            continue;
        }
        hidden = found[1].eq_ignore_ascii_case("display")
            && value
                .trim_matches(|c| matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' '))
                .eq_ignore_ascii_case("none");
    }
    hidden
}

/// What a part read needs beyond its text: Word's style visibility, ODF's text styles and
/// hidden layers, which are filled in while a styles part is read.
pub enum WordStyles<'a> {
    None,
    Definitions,
    Hidden(&'a mut WordStyleVisibility),
}

pub struct Options<'a> {
    pub extension: &'a str,
    pub word_styles: WordStyles<'a>,
    pub odf_text_styles: Option<&'a mut OdfTextStyles>,
    pub odf_hidden_layers: Option<&'a mut HashSet<String>>,
    pub partial: bool,
}

struct Builder<'a> {
    tree: Tree,
    stack: Vec<usize>,
    options: Options<'a>,
    odf: bool,
    xlsx: bool,
    word_merge_tables: HashSet<usize>,
    epub_branches: Option<HashMap<usize, usize>>,
    root_tag_name: Option<String>,
    nodes: usize,
}

const NODE_LIMIT: &str = "XML node limit";

impl Builder<'_> {
    fn ns(&self, name: &str, extra: Option<usize>) -> Option<&str> {
        match extra {
            None => namespace_of(&self.tree, name, &self.stack),
            Some(node) => {
                let mut scope = self.stack.clone();
                scope.push(node);
                namespace_of(&self.tree, name, &scope)
            }
        }
    }

    fn scope_with(&self, node: usize) -> Vec<usize> {
        let mut scope = self.stack.clone();
        scope.push(node);
        scope
    }

    fn is_spreadsheet(&self, id: usize) -> bool {
        matches!(
            self.tree.nodes[id].xlsx_namespace,
            XlsxNs::Null | XlsxNs::Spreadsheet
        )
    }

    fn close(&mut self) -> Result<(), Stop> {
        let ext = self.options.extension;
        let node = self.stack.pop().expect("open element");
        let parent = *self.stack.last().expect("root");
        let tag_name = self.tree.nodes[node].tag_name.clone();
        let raw = self.tree.nodes[node].raw.clone();
        let name = self.tree.nodes[node].name.clone();
        let scope = self.scope_with(node);
        if self.epub_branches.is_some()
            && matches!(name.as_str(), "switch" | "case" | "default")
            && namespace_of(&self.tree, &tag_name, &scope) == Some(EPUB_OPS_NS)
        {
            let Some(branches) = self.epub_branches.as_mut() else {
                unreachable!("checked above")
            };
            if name == "switch" {
                let branch = branches.get(&node).copied();
                let visible = branch.filter(|branch| {
                    self.tree.nodes[node]
                        .children
                        .iter()
                        .any(|child| matches!(child, Child::Node(id) if id == branch))
                });
                let (kids, has_text) = match visible {
                    Some(id) => (
                        self.tree.nodes[id].children.clone(),
                        self.tree.nodes[id].has_text,
                    ),
                    None => (Vec::new(), false),
                };
                self.tree.nodes[node].children = kids;
                self.tree.nodes[node].has_text = has_text;
            } else if self.tree.nodes[parent].name == "switch"
                && branches
                    .get(&parent)
                    .is_none_or(|chosen| self.tree.nodes[*chosen].name != "case")
            {
                let required = raw.get("required-namespace").map(str::trim);
                let supported = required == Some(MATHML_NS) || required == Some(SVG_NS);
                if name == "default" && !branches.contains_key(&parent) {
                    branches.insert(parent, node);
                }
                if name == "case"
                    && supported
                    && raw
                        .get("required-modules")
                        .is_none_or(|m| m.trim().is_empty())
                {
                    branches.insert(parent, node);
                }
            }
        }
        if self.xlsx && name == "v" && self.tree.nodes[node].children.len() > 1 {
            let joined = self.tree.own_text(node);
            self.tree.nodes[node].children = vec![Child::Text(joined)];
        }
        if let Some(None) = self.tree.nodes[parent].xlsx_column_alternate_content
            && self.tree.nodes[node].xlsx_namespace == XlsxNs::MarkupCompatibility
        {
            let requires = raw.get("Requires").map(str::trim).filter(|r| !r.is_empty());
            let chosen = name == "Fallback"
                || (name == "Choice"
                    && requires.is_some_and(|requires| {
                        requires.split_whitespace().all(|prefix| {
                            in_set(
                                namespace_of(&self.tree, &format!("{prefix}:_"), &scope),
                                SPREADSHEETML,
                            )
                        })
                    }));
            if chosen {
                self.tree.nodes[parent].xlsx_column_alternate_content = Some(Some(node));
            }
        }
        if ext == ".docx"
            && name == "hMerge"
            && self.tree.nodes[parent].name == "tcPr"
            && in_set(
                namespace_of(&self.tree, &tag_name, &scope),
                WORDPROCESSINGML,
            )
        {
            let value = raw
                .0
                .iter()
                .find(|(attr, _)| {
                    attr.ends_with(":val")
                        && in_set(namespace_of(&self.tree, attr, &scope), WORDPROCESSINGML)
                })
                .map(|(_, value)| value.trim().to_owned());
            if self.tree.nodes[parent].word_horizontal_merge.is_none() {
                self.tree.nodes[parent].word_horizontal_merge =
                    Some(value.unwrap_or_else(|| "continue".into()));
            }
        }
        if ext == ".docx"
            && self.tree.nodes[node].word_horizontal_merge.is_some()
            && self.tree.nodes[parent].name == "tc"
            && in_set(
                namespace_of(&self.tree, &tag_name, &scope),
                WORDPROCESSINGML,
            )
        {
            if self.tree.nodes[parent].word_horizontal_merge.is_none() {
                self.tree.nodes[parent].word_horizontal_merge =
                    self.tree.nodes[node].word_horizontal_merge.clone();
            }
            if let Some(table) = self
                .stack
                .iter()
                .rev()
                .find(|id| self.tree.nodes[**id].name == "tbl")
            {
                self.word_merge_tables.insert(*table);
            }
        }
        if ext == ".docx"
            && name == "vMerge"
            && self.tree.nodes[parent].name == "tcPr"
            && let Some(table) = self
                .stack
                .iter()
                .rev()
                .find(|id| self.tree.nodes[**id].name == "tbl")
        {
            self.word_merge_tables.insert(*table);
        }
        if self.word_merge_tables.contains(&node) {
            super::text::mark_word_merge_continuations(&mut self.tree, node);
        }
        if self.options.odf_text_styles.is_some()
            && name == "style"
            && matches!(
                self.tree.nodes[parent].name.as_str(),
                "styles" | "automatic-styles"
            )
        {
            let family = odf_attribute(&self.tree, &raw, "family", &scope, ODF_STYLE_NS);
            if namespace_of(&self.tree, &tag_name, &scope) == Some(ODF_STYLE_NS)
                && matches!(family, Some("text" | "paragraph"))
                && let Some(style_name) =
                    odf_attribute(&self.tree, &raw, "name", &scope, ODF_STYLE_NS)
            {
                let parent_style =
                    odf_attribute(&self.tree, &raw, "parent-style-name", &scope, ODF_STYLE_NS)
                        .map(str::to_owned);
                let hidden = self.tree.nodes[node].odf_style_hidden;
                let common = self.tree.nodes[parent].name == "styles";
                let Some(styles) = self.options.odf_text_styles.as_mut() else {
                    unreachable!("checked above")
                };
                let family = if family == Some("text") {
                    &mut styles.text
                } else {
                    &mut styles.paragraph
                };
                let map = if common {
                    &mut family.common
                } else {
                    &mut family.automatic
                };
                map.insert(
                    style_name.to_owned(),
                    super::styles::OdfTextStyle {
                        parent: parent_style,
                        hidden,
                        resolved: None,
                    },
                );
            }
        }
        let is_odf_hidden_text = ext == ".odt"
            && name == "hidden-text"
            && namespace_of(&self.tree, &tag_name, &scope) == Some(ODF_TEXT_NS);
        if ext == ".pptx" && name == "cNvPr" {
            let flag = raw.get("hidden").map(str::trim);
            if let Some(&drawing) = self
                .stack
                .len()
                .checked_sub(2)
                .and_then(|i| self.stack.get(i))
                && matches!(flag, Some("true" | "1"))
                && PPTX_DRAWING_PROPERTIES
                    .iter()
                    .any(|(drawing_name, properties)| {
                        *drawing_name == self.tree.nodes[drawing].name
                            && *properties == self.tree.nodes[parent].name
                    })
                && in_set(namespace_of(&self.tree, &tag_name, &scope), PRESENTATIONML)
            {
                self.tree.nodes[drawing].pptx_hidden = true;
            }
        }
        if ext == ".docx"
            && name == "docPr"
            && matches!(self.tree.nodes[parent].name.as_str(), "anchor" | "inline")
            && matches!(raw.get("hidden").map(str::trim), Some("true" | "1"))
            && in_set(namespace_of(&self.tree, &tag_name, &scope), WORD_DRAWING)
        {
            self.tree.nodes[parent].docx_hidden = true;
        }
        if ext == ".docx" && name == "outlineLvl" && self.tree.nodes[parent].name == "pPr" {
            let owner = self
                .stack
                .len()
                .checked_sub(2)
                .and_then(|i| self.stack.get(i))
                .copied();
            let outline = self.tree.nodes[node]
                .attrs
                .get("val")
                .and_then(super::text::js_integer);
            if let (Some(owner), Some(outline)) = (owner, outline)
                && matches!(self.tree.nodes[owner].name.as_str(), "p" | "style")
                && (0..=9).contains(&outline)
            {
                self.tree.nodes[owner].word_outline_heading_level =
                    Some(if outline == 9 { 0 } else { outline + 1 });
            }
        }
        let is_mathml_alternative = self.tree.nodes[parent].mathml_first_child_seen == Some(true);
        if self.tree.nodes[parent].mathml_first_child_seen == Some(false) {
            self.tree.nodes[parent].mathml_first_child_seen = Some(true);
        }
        let mut word_run_hidden = false;
        if ext == ".docx" && name == "r" {
            let properties: Vec<usize> = children(&self.tree, node)
                .into_iter()
                .filter(|child| self.tree.nodes[*child].name == "rPr")
                .flat_map(|child| children(&self.tree, child))
                .collect();
            let direct = word_vanish(
                properties
                    .iter()
                    .find(|property| self.tree.nodes[**property].name == "vanish")
                    .map(|property| &self.tree.nodes[*property].attrs),
            );
            word_run_hidden = match direct {
                Some(direct) => direct,
                None => {
                    let in_word = in_set(
                        namespace_of(&self.tree, &tag_name, &scope),
                        WORDPROCESSINGML,
                    );
                    match &mut self.options.word_styles {
                        WordStyles::Hidden(styles) if in_word => {
                            let style_id =
                                super::text::word_style_child(&self.tree, Some(node), "rPr")
                                    .and_then(|rpr| {
                                        super::text::word_style_child(
                                            &self.tree,
                                            Some(rpr),
                                            "rStyle",
                                        )
                                    })
                                    .and_then(|r| {
                                        self.tree.nodes[r]
                                            .word_style_attrs
                                            .as_ref()
                                            .and_then(|attrs| attrs.get("val").map(str::to_owned))
                                    });
                            styles.hidden(&self.tree, style_id.as_deref(), &self.stack)
                        }
                        _ => false,
                    }
                }
            };
        }
        let is_compatibility_choice = name == "Choice"
            && self.tree.nodes[node].markup_compatibility
            && self.tree.nodes[parent].name == "AlternateContent"
            && self.tree.nodes[parent].markup_compatibility;
        if self.odf && (name == "p" || name == "h") {
            super::text::collapse_odf_whitespace(&mut self.tree, node);
        }
        if self.tree.nodes[node].docx_hidden {
            self.tree.nodes[parent].docx_hidden_content = true;
        }
        let epub_root = (ext == ".epub").then(|| {
            let id = self.stack.get(1).copied().unwrap_or(node);
            self.tree.nodes[id].name.clone()
        });
        let epub_html = epub_root.as_deref() == Some("html");
        let n = &self.tree.nodes[node];
        let drop = n.pptx_hidden
            || n.docx_hidden
            || (n.odf_span_hidden == Some(true) && n.children.is_empty())
            || (n.odf_paragraph_hidden == Some(true)
                && namespace_of(&self.tree, &tag_name, &scope) == Some(ODF_TEXT_NS))
            || is_mathml_alternative
            || (ext == ".epub"
                && name == "template"
                && is_xhtml_element(&self.tree, &tag_name, &scope, self.root_tag_name.as_deref()))
            || (ext == ".epub"
                && name == "metadata"
                && namespace_of(&self.tree, &tag_name, &scope) == Some(SVG_NS))
            || (epub_html
                && raw.has("hidden")
                && !raw
                    .get("hidden")
                    .unwrap_or("")
                    .eq_ignore_ascii_case("until-found"))
            || ((epub_html || epub_root.as_deref() == Some("svg"))
                && has_important_display_none(raw.get("style").unwrap_or("")))
            || (ext == ".docx" && name == "del")
            || word_run_hidden
            || (self.odf && name == "annotation" && self.tree.nodes[parent].name != "semantics")
            || (self.odf
                && odf_off_screen(
                    odf_attribute(&self.tree, &raw, "display", &scope, ODF_DRAW_OOO_NS)
                        .unwrap_or(""),
                )
                && odf_attribute(&self.tree, &raw, "display", &scope, ODF_DRAW_OOO_NS).is_some())
            || self
                .options
                .odf_hidden_layers
                .as_ref()
                .is_some_and(|layers| {
                    layers.contains(
                        odf_attribute(&self.tree, &raw, "layer", &scope, ODF_DRAW_NS).unwrap_or(""),
                    )
                })
            || (is_odf_hidden_text && is_hidden_odf_field(&self.tree, &raw, &scope))
            || (ext == ".odt"
                && name == "section"
                && is_hidden_odf_section(&self.tree, &tag_name, &raw, &scope))
            || (ext == ".pptx"
                && name == "timing"
                && self.stack.iter().all(|id| {
                    matches!(
                        self.tree.nodes[*id].name.as_str(),
                        "root" | "sld" | "AlternateContent" | "Choice" | "Fallback"
                    )
                }))
            || (ext == ".odp"
                && (name == "page-thumbnail"
                    || (name == "frame"
                        && namespace_of(&self.tree, &tag_name, &scope) == Some(ODF_DRAW_NS)
                        && ODP_NOTES_PLACEHOLDERS.contains(
                            &odf_attribute(&self.tree, &raw, "class", &scope, ODF_PRESENTATION_NS)
                                .unwrap_or(""),
                        )))
                && self
                    .stack
                    .iter()
                    .any(|id| self.tree.nodes[*id].name == "notes"))
            || (ext == ".ods"
                && self
                    .stack
                    .iter()
                    .any(|id| self.tree.nodes[*id].name == "table-cell")
                && namespace_of(&self.tree, &tag_name, &scope) == Some(ODF_DRAW_NS))
            || (is_compatibility_choice && self.tree.nodes[parent].has_selected_choice);
        if drop {
            self.tree.nodes[parent].children.pop();
            if word_run_hidden {
                let fields: Vec<Child> = children(&self.tree, node)
                    .into_iter()
                    .filter(|child| self.tree.nodes[*child].name == "fldChar")
                    .map(Child::Node)
                    .collect();
                self.tree.nodes[parent].children.extend(fields);
            }
            return Ok(());
        }
        if ext == ".docx"
            && name == "ruby"
            && in_set(
                namespace_of(&self.tree, &tag_name, &scope),
                WORDPROCESSINGML,
            )
        {
            let kids = children(&self.tree, node);
            let base = kids
                .iter()
                .find(|c| self.tree.nodes[**c].name == "rubyBase")
                .copied();
            let reading = kids
                .iter()
                .find(|c| self.tree.nodes[**c].name == "rt")
                .copied();
            if let (Some(base), Some(reading)) = (base, reading)
                && self.tree.nodes[base].has_text
                && self.tree.nodes[reading].has_text
            {
                self.tree.nodes[node].children = vec![
                    Child::Node(base),
                    Child::Text("(".into()),
                    Child::Node(reading),
                    Child::Text(")".into()),
                ];
            }
        }
        if ext == ".odt"
            && name == "note"
            && namespace_of(&self.tree, &tag_name, &scope) == Some(ODF_TEXT_NS)
        {
            let kids = children(&self.tree, node);
            let citation = kids
                .iter()
                .find(|c| self.tree.nodes[**c].name == "note-citation")
                .copied();
            let body = kids
                .iter()
                .find(|c| self.tree.nodes[**c].name == "note-body")
                .copied();
            if let (Some(citation), Some(body)) = (citation, body)
                && self.tree.nodes[citation].has_text
                && self.tree.nodes[body].has_text
            {
                self.tree.nodes[body].odf_inline_paragraphs = true;
                self.tree.nodes[node].children = vec![
                    Child::Text("[".into()),
                    Child::Node(citation),
                    Child::Text(": ".into()),
                    Child::Node(body),
                    Child::Text("]".into()),
                ];
            }
        }
        if is_odf_hidden_text
            && self.tree.nodes[node].odf_span_hidden != Some(true)
            && let Some(value) =
                odf_attribute(&self.tree, &raw, "string-value", &scope, ODF_TEXT_NS)
        {
            let value = value.to_owned();
            self.tree.nodes[node].has_text = !super::text::js_trim(&value).is_empty();
            self.tree.nodes[node].children = vec![Child::Text(value)];
        }
        if self.odf
            && name == "ruby"
            && namespace_of(&self.tree, &tag_name, &scope) == Some(ODF_TEXT_NS)
        {
            let kids = children(&self.tree, node);
            let base = kids
                .iter()
                .find(|c| self.tree.nodes[**c].name == "ruby-base")
                .copied();
            let reading = kids
                .iter()
                .find(|c| self.tree.nodes[**c].name == "ruby-text")
                .copied();
            if let (Some(base), Some(reading)) = (base, reading)
                && self.tree.nodes[base].has_text
                && self.tree.nodes[reading].has_text
            {
                self.tree.nodes[node].children = vec![
                    Child::Node(base),
                    Child::Text("(".into()),
                    Child::Node(reading),
                    Child::Text(")".into()),
                ];
            }
        }
        if ext == ".epub"
            && name == "ruby"
            && self
                .stack
                .get(1)
                .is_some_and(|id| self.tree.nodes[*id].name == "html")
        {
            super::text::separate_ruby_readings(&mut self.tree, node);
        }
        if name == "Fallback" && !retain_compatibility_fallback(&mut self.tree, parent, node) {
            return Ok(());
        }
        if ext == ".epub"
            && name == "img"
            && self
                .stack
                .get(1)
                .is_some_and(|id| self.tree.nodes[*id].name == "html")
            && let Some(alt) = raw.get("alt")
            && !super::text::js_trim(alt).is_empty()
            && !super::text::img_style_hidden(raw.get("style").unwrap_or(""))
        {
            self.tree.nodes[node].image_description = Some(alt.to_owned());
            self.tree.nodes[node].has_text = true;
        }
        if self.odf
            && name != "page"
            && namespace_of(&self.tree, &tag_name, &scope) == Some(ODF_DRAW_NS)
        {
            let labels: Vec<usize> = children(&self.tree, node)
                .into_iter()
                .filter(|c| matches!(self.tree.nodes[*c].name.as_str(), "title" | "desc"))
                .collect();
            let description = labels
                .iter()
                .map(|label| self.tree.own_text(*label))
                .collect::<Vec<_>>()
                .join(" ");
            let description =
                super::text::js_trim(&super::text::collapse_js_space(&description)).to_owned();
            if !description.is_empty() {
                let alt = self.tree.add(Node {
                    name: "desc".into(),
                    image_description: Some(description),
                    has_text: true,
                    ..Node::default()
                });
                let first = labels[0];
                let kids = std::mem::take(&mut self.tree.nodes[node].children);
                self.tree.nodes[node].children = kids
                    .into_iter()
                    .filter_map(|child| match child {
                        Child::Node(id) if id == first => Some(Child::Node(alt)),
                        Child::Node(id) if labels.contains(&id) => None,
                        other => Some(other),
                    })
                    .collect();
            }
        }
        let has_content = self.tree.nodes[node].has_text || name == "noBreakHyphen";
        if hidden(&name) || (!has_content && !self.tree.nodes[node].docx_hidden_content) {
            return Ok(());
        }
        if has_content {
            self.tree.nodes[parent].has_text = true;
        }
        if self.tree.nodes[node].docx_hidden_content {
            self.tree.nodes[parent].docx_hidden_content = true;
        }
        if name == "Choice" {
            self.tree.nodes[parent].has_text_choice = true;
        }
        if is_compatibility_choice {
            self.tree.nodes[parent].has_selected_choice = true;
            let kids = std::mem::take(&mut self.tree.nodes[parent].children);
            let tree = &self.tree;
            let kept: Vec<Child> = kids
                .into_iter()
                .filter(|child| match child {
                    Child::Text(_) => true,
                    Child::Node(id) => {
                        *id == node
                            || !(tree.nodes[*id].name == "Choice"
                                && tree.nodes[*id].markup_compatibility)
                    }
                })
                .collect();
            self.tree.nodes[parent].children = kept;
        }
        Ok(())
    }
}

impl sax::Handler for Builder<'_> {
    fn open_tag(&mut self, tag_name: &str, attributes: Vec<(String, String)>) -> Result<(), Stop> {
        let ext = self.options.extension;
        if self.stack.len() > 128 {
            return Err(Stop::Truncation("XML structure limit"));
        }
        self.nodes += 1;
        if self.nodes > 200_000 {
            return Err(Stop::Truncation(NODE_LIMIT));
        }
        if self.root_tag_name.is_none() {
            self.root_tag_name = Some(tag_name.to_owned());
        }
        let name = tag_name.rsplit(':').next().unwrap_or(tag_name).to_owned();
        let mut attrs = Attrs::default();
        for (key, value) in &attributes {
            let local = key.rsplit(':').next().unwrap_or(key);
            let only_qualified = (ext == ".epub"
                && matches!(local, "colspan" | "rowspan" | "xmlns"))
                || (ext == ".pptx" && local == "firstSlideNum")
                || ((self.odf || self.xlsx || ext == ".docx") && local == "xmlns")
                || (self.xlsx && name == "col");
            attrs.set(key, value);
            if !only_qualified {
                attrs.set(local, value);
            }
        }
        let raw = Attrs(attributes);
        let mut node = Node {
            name: name.clone(),
            tag_name: tag_name.to_owned(),
            attrs,
            raw,
            ..Node::default()
        };
        if ext == ".epub" && name == "table" {
            node.epub_table = true;
        }
        if self.odf && name == "s" {
            node.space_count = Some(repeat_count(node.attrs.get("c"), 0).map_err(Stop::Fail)?);
        }
        let parent = *self.stack.last().expect("root");
        let id = self.tree.add(node);
        self.tree.nodes[parent].children.push(Child::Node(id));
        self.stack.push(id);
        let raw = self.tree.nodes[id].raw.clone();
        if self.xlsx
            && matches!(
                name.as_str(),
                "worksheet" | "cols" | "col" | "AlternateContent" | "Choice" | "Fallback"
            )
        {
            let namespace = self.ns(tag_name, None).map(str::to_owned);
            let value = match namespace.as_deref() {
                Some(ns) if SPREADSHEETML.contains(&ns) => XlsxNs::Spreadsheet,
                Some(MARKUP_COMPATIBILITY_NS) => XlsxNs::MarkupCompatibility,
                Some(_) => XlsxNs::Other,
                None if !tag_name.contains(':') => XlsxNs::Null,
                None => XlsxNs::Unset,
            };
            self.tree.nodes[id].xlsx_namespace = value;
            if name == "AlternateContent"
                && namespace.as_deref() == Some(MARKUP_COMPATIBILITY_NS)
                && ((self.is_spreadsheet(parent)
                    && ((self.tree.nodes[parent].name == "worksheet" && self.stack.len() == 3)
                        || self.tree.nodes[parent].name == "cols"))
                    || (self.tree.nodes[parent].xlsx_namespace == XlsxNs::MarkupCompatibility
                        && matches!(self.tree.nodes[parent].name.as_str(), "Choice" | "Fallback")
                        && self
                            .stack
                            .len()
                            .checked_sub(3)
                            .and_then(|i| self.stack.get(i))
                            .is_some_and(|g| {
                                self.tree.nodes[*g].xlsx_column_alternate_content.is_some()
                            })))
            {
                self.tree.nodes[id].xlsx_column_alternate_content = Some(None);
            }
        }
        if !matches!(self.options.word_styles, WordStyles::None)
            && WORD_STYLE_ELEMENTS.contains(&name.as_str())
            && in_set(self.ns(tag_name, None), WORDPROCESSINGML)
        {
            let mut style_attrs = Attrs::default();
            for (attr, value) in &raw.0 {
                if let Some(colon) = attr.find(':') {
                    let local = &attr[colon + 1..];
                    if WORD_STYLE_ATTRIBUTES.contains(&local)
                        && in_set(self.ns(attr, None), WORDPROCESSINGML)
                    {
                        style_attrs.set(local, value);
                    }
                }
            }
            self.tree.nodes[id].word_style_attrs = Some(style_attrs);
        }
        if self.options.odf_text_styles.is_some() {
            if self.tree.nodes[parent].odf_span_hidden == Some(true) {
                self.tree.nodes[id].odf_span_hidden = Some(true);
            }
            let Some(styles) = self.options.odf_text_styles.as_mut() else {
                unreachable!("checked above")
            };
            let family = if name == "span" {
                &mut styles.text
            } else {
                &mut styles.paragraph
            };
            if matches!(name.as_str(), "span" | "p" | "h")
                && family.common.len() + family.automatic.len() > 0
                && namespace_of(&self.tree, tag_name, &self.stack) == Some(ODF_TEXT_NS)
            {
                let style = odf_attribute(&self.tree, &raw, "style-name", &self.stack, ODF_TEXT_NS);
                if let Some(style) = style
                    && let Some(hidden) = odf_text_style_hidden(family, style)
                {
                    self.tree.nodes[id].odf_span_hidden = Some(hidden);
                }
            }
            if name == "text-properties"
                && self.tree.nodes[parent].name == "style"
                && namespace_of(&self.tree, tag_name, &self.stack) == Some(ODF_STYLE_NS)
            {
                let display = odf_attribute(&self.tree, &raw, "display", &self.stack, ODF_TEXT_NS)
                    .map(super::text::js_trim);
                if matches!(display, Some("none" | "true")) {
                    self.tree.nodes[parent].odf_style_hidden = Some(display == Some("none"));
                }
            }
        }
        if self.options.odf_hidden_layers.is_some()
            && name == "layer"
            && namespace_of(&self.tree, tag_name, &self.stack) == Some(ODF_DRAW_NS)
            && odf_off_screen(
                odf_attribute(&self.tree, &raw, "display", &self.stack, ODF_DRAW_NS).unwrap_or("x"),
            )
            && let Some(layer) = odf_attribute(&self.tree, &raw, "name", &self.stack, ODF_DRAW_NS)
            && !layer.is_empty()
        {
            let layer = layer.to_owned();
            self.options
                .odf_hidden_layers
                .as_mut()
                .expect("layers")
                .insert(layer);
        }
        let draw = self.odf && namespace_of(&self.tree, tag_name, &self.stack) == Some(ODF_DRAW_NS);
        if self.odf && name == "text-box" && draw {
            self.tree.nodes[id].odf_inline_paragraphs = true;
        }
        let anchor = if draw {
            odf_attribute(&self.tree, &raw, "anchor-type", &self.stack, ODF_TEXT_NS)
                .map(|a| super::text::js_trim(a).to_owned())
        } else {
            None
        };
        match anchor.as_deref() {
            Some("as-char") => self.tree.nodes[id].odf_inline_paragraphs = true,
            Some(a) if !a.is_empty() => self.tree.nodes[id].odf_floating = true,
            _ => {}
        }
        if ext == ".odt"
            && name == "hidden-paragraph"
            && namespace_of(&self.tree, tag_name, &self.stack) == Some(ODF_TEXT_NS)
            && let Some(paragraph) = self
                .stack
                .iter()
                .rev()
                .find(|a| matches!(self.tree.nodes[**a].name.as_str(), "p" | "h"))
                .copied()
            && self.tree.nodes[paragraph].odf_paragraph_hidden != Some(false)
        {
            let hidden = is_hidden_odf_field(&self.tree, &raw, &self.stack);
            self.tree.nodes[paragraph].odf_paragraph_hidden = Some(hidden);
        }
        if ext == ".epub"
            && name == "semantics"
            && namespace_of(&self.tree, tag_name, &self.stack) == Some(MATHML_NS)
        {
            self.tree.nodes[id].mathml_first_child_seen = Some(false);
        }
        if ext == ".epub"
            && matches!(
                name.as_str(),
                "nav" | "main" | "details" | "summary" | "center"
            )
            && is_xhtml_element(
                &self.tree,
                tag_name,
                &self.stack,
                self.root_tag_name.as_deref(),
            )
        {
            self.tree.nodes[id].epub_block = true;
        }
        if matches!(name.as_str(), "AlternateContent" | "Choice")
            && namespace_of(&self.tree, tag_name, &self.stack) == Some(MARKUP_COMPATIBILITY_NS)
        {
            self.tree.nodes[id].markup_compatibility = true;
        }
        Ok(())
    }

    fn close_tag(&mut self) -> Result<(), Stop> {
        self.close()
    }

    fn text(&mut self, value: String) -> Result<(), Stop> {
        self.add_text(value);
        Ok(())
    }

    fn cdata(&mut self, value: String) -> Result<(), Stop> {
        self.add_text(value);
        Ok(())
    }
}

impl Builder<'_> {
    fn add_text(&mut self, value: String) {
        let ext = self.options.extension;
        let id = *self.stack.last().expect("root");
        let node = &mut self.tree.nodes[id];
        if node.odf_span_hidden == Some(true) {
            return;
        }
        let ignore_indentation = ext == ".docx" || ext == ".pptx";
        if ignore_indentation
            && node.name != "t"
            && value.chars().all(|c| matches!(c, '\t' | '\n' | '\r' | ' '))
        {
            return;
        }
        if !super::text::js_trim(&value).is_empty() {
            node.has_text = true;
        }
        node.children.push(Child::Text(value));
    }
}

/// `xml()`: one part as a tree. A partial part keeps what was read before the node limit.
pub fn xml(source: &str, options: Options<'_>) -> Result<Tree, Stop> {
    let ext = options.extension;
    let partial = options.partial;
    let mut builder = Builder {
        tree: Tree::empty(),
        stack: vec![0],
        odf: matches!(ext, ".odt" | ".ods" | ".odp"),
        xlsx: ext == ".xlsx",
        word_merge_tables: HashSet::new(),
        epub_branches: (ext == ".epub").then(HashMap::new),
        root_tag_name: None,
        nodes: 0,
        options,
    };
    let entities = (ext == ".epub").then_some(super::entities::ENTITIES);
    match sax::parse(source, entities, &mut builder) {
        Ok(()) => {}
        Err(Stop::Truncation(NODE_LIMIT)) if partial => {
            let cut = builder
                .stack
                .iter()
                .position(|id| PARTIAL_DROPPED.contains(&builder.tree.nodes[*id].name.as_str()));
            if let Some(cut) = cut
                && cut > 0
            {
                let holder = builder.stack[cut - 1];
                builder.tree.nodes[holder].children.pop();
                builder.stack.truncate(cut);
            }
            while builder.stack.len() > 1 {
                builder.close()?;
            }
            builder.tree.nodes[0].truncated = true;
        }
        Err(error) => return Err(error),
    }
    Ok(builder.tree)
}
