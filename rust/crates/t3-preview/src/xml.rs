//! XML parts of a document (`documentPreviewXml.ts`), with their names under the prefixes the
//! web's readers use, whatever a file calls them.

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
use roxmltree::{Document, Error, Node, ParsingOptions};

use crate::protocol::Failure;

const MAX_TEXT: usize = 8 * 1024 * 1024;
const MAX_NODES: u32 = 100_000;
const MAX_DEPTH: usize = 100;

const NAMESPACES: [(&str, &str); 12] = [
    ("urn:oasis:names:tc:opendocument:xmlns:office:1.0", "office"),
    ("urn:oasis:names:tc:opendocument:xmlns:style:1.0", "style"),
    ("urn:oasis:names:tc:opendocument:xmlns:table:1.0", "table"),
    ("urn:oasis:names:tc:opendocument:xmlns:text:1.0", "text"),
    ("urn:oasis:names:tc:opendocument:xmlns:drawing:1.0", "draw"),
    (
        "urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0",
        "fo",
    ),
    (
        "urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0",
        "svg",
    ),
    (
        "urn:oasis:names:tc:opendocument:xmlns:presentation:1.0",
        "presentation",
    ),
    (
        "urn:oasis:names:tc:opendocument:xmlns:manifest:1.0",
        "manifest",
    ),
    ("http://openoffice.org/2010/draw", "drawooo"),
    ("http://www.w3.org/1999/xlink", "xlink"),
    ("http://www.w3.org/XML/1998/namespace", "xml"),
];

/// `officeXmlDecoder`. A document type is passed over, unless it declares something.
pub fn decode(bytes: &[u8]) -> Result<String, Failure> {
    let encoding = match bytes {
        [0xff, 0xfe, ..] | [b'<', 0, ..] => UTF_16LE,
        [0xfe, 0xff, ..] | [0, b'<', ..] => UTF_16BE,
        _ => {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
            let declaration = head.strip_prefix("<?xml").and_then(|head| {
                let (declaration, _) = head.split_once("?>")?;
                let (_, value) = declaration.split_once("encoding")?;
                let value = value.trim_start().strip_prefix('=')?.trim_start();
                let quote = value.chars().next()?;
                value[1..].split(quote).next().map(str::to_owned)
            });
            match declaration {
                Some(label) => Encoding::for_label(label.as_bytes()).ok_or(Failure::XmlInvalid)?,
                None => UTF_8,
            }
        }
    };
    without_doctype(&encoding.decode(bytes).0)
}

fn without_doctype(source: &str) -> Result<String, Failure> {
    let mark = b"<!doctype";
    let at = source
        .as_bytes()
        .windows(mark.len())
        .position(|part| part.eq_ignore_ascii_case(mark));
    let Some(at) = at else {
        return Ok(source.to_owned());
    };
    let rest = &source[at..];
    let end = rest.find('>').ok_or(Failure::XmlInvalid)?;
    let declares = rest[..end]
        .split_once('[')
        .is_some_and(|(_, inside)| !inside.trim_end().trim_end_matches(']').trim().is_empty());
    if declares {
        return Err(Failure::XmlInvalid);
    }
    Ok(format!("{} {}", &source[..at], &rest[end + 1..]))
}

pub fn parse(source: &str) -> Result<Document<'_>, Failure> {
    if source.len() > MAX_TEXT {
        return Err(Failure::XmlInvalid);
    }
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_NODES,
        ..ParsingOptions::default()
    };
    let document = Document::parse_with_options(source, options).map_err(|error| match error {
        Error::NodesLimitReached => Failure::XmlTooMuchContent,
        _ => Failure::XmlInvalid,
    })?;
    if deeper(document.root(), MAX_DEPTH) {
        return Err(Failure::XmlTooDeep);
    }
    Ok(document)
}

fn deeper(node: Node, left: usize) -> bool {
    node.children()
        .any(|child| left == 0 || deeper(child, left - 1))
}

/// An element's prefix and name; both empty for anything else.
pub fn name<'a>(node: Node<'a, '_>) -> (&'static str, &'a str) {
    if !node.is_element() {
        return ("", "");
    }
    let tag = node.tag_name();
    let known = |uri| NAMESPACES.iter().find(|(known, _)| *known == uri);
    let prefix = tag.namespace().and_then(known).map_or("?", |known| known.1);
    (prefix, tag.name())
}

/// The value of an attribute named like `text:style-name`.
pub fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    let (prefix, local) = name.split_once(':')?;
    let (uri, _) = NAMESPACES.iter().find(|(_, known)| *known == prefix)?;
    node.attribute((*uri, local))
}

/// The nearest elements of a name below a node, none inside a `skip`.
pub fn find<'a, 'i>(
    node: Node<'a, 'i>,
    wanted: (&str, &str),
    skip: Option<(&str, &str)>,
) -> Vec<Node<'a, 'i>> {
    fn walk<'a, 'i>(
        node: Node<'a, 'i>,
        wanted: (&str, &str),
        skip: Option<(&str, &str)>,
        found: &mut Vec<Node<'a, 'i>>,
    ) {
        for child in node.children().filter(Node::is_element) {
            let name = name(child);
            if Some(name) == skip {
                continue;
            }
            if name == wanted {
                found.push(child);
            } else {
                walk(child, wanted, skip, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(node, wanted, skip, &mut found);
    found
}

/// `text`: what an element says, with OpenDocument's own spaces and breaks.
pub fn text(node: Node) -> Result<String, Failure> {
    let mut out = String::new();
    write_text(node, &mut out)?;
    Ok(out)
}

fn write_text(node: Node, out: &mut String) -> Result<(), Failure> {
    if node.is_text() {
        out.push_str(node.text().unwrap_or_default());
        return Ok(());
    }
    match name(node) {
        ("office", "annotation") => {}
        ("text", "s") => out.push_str(&" ".repeat(spaces(node)?)),
        ("text", "tab") => out.push('\t'),
        ("text", "line-break") => out.push('\n'),
        _ => {
            for child in node.children() {
                write_text(child, out)?;
            }
        }
    }
    Ok(())
}

/// How many spaces a `text:s` stands for.
pub fn spaces(node: Node) -> Result<usize, Failure> {
    Ok(repeat(attr(node, "text:c"), 0)?.min(100) as usize)
}

/// A repeat count, 1 where none is given.
pub fn repeat(value: Option<&str>, least: u64) -> Result<u64, Failure> {
    let count = value.map_or(Ok(1), |value| value.trim().parse::<u64>());
    count
        .ok()
        .filter(|count| *count >= least && *count < 1 << 53)
        .ok_or(Failure::RepeatedContentInvalid)
}
