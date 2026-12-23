//! An ebook's XML and HTML files as one tree, with their names under the prefixes the web's
//! reader uses.

use html5ever::data::NAMED_ENTITIES;
use html5ever::tendril::TendrilSink;
use html5ever::{ParseOpts, parse_document};
use markup5ever_rcdom::{NodeData, RcDom};

use crate::protocol::Failure;
use crate::xml;

const MAX_DEPTH: usize = 100;
const MAX_NODES: usize = 100_000;
/// The longest chapter read as a browser reads damaged HTML.
const MAX_SOUP: usize = 2 * 1024 * 1024;

const NAMESPACES: [(&str, &str); 10] = [
    ("http://www.w3.org/1999/xhtml", ""),
    ("http://www.idpf.org/2007/opf", ""),
    ("http://www.daisy.org/z3986/2005/ncx/", ""),
    ("urn:oasis:names:tc:opendocument:xmlns:container", ""),
    ("http://www.w3.org/2000/svg", "svg:"),
    ("http://www.w3.org/1998/Math/MathML", "math:"),
    ("http://www.idpf.org/2007/ops", "epub:"),
    ("http://www.w3.org/1999/xlink", "xlink:"),
    ("http://www.w3.org/2001/04/xmlenc#", "enc:"),
    ("http://purl.org/dc/elements/1.1/", "dc:"),
];

#[derive(Debug)]
pub enum Node {
    Text(String),
    Element(Element),
}

#[derive(Debug, Default)]
pub struct Element {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
}

impl Element {
    pub fn attr(&self, name: &str) -> Option<&str> {
        let found = self.attrs.iter().find(|(known, _)| known == name);
        found.map(|(_, value)| value.as_str())
    }

    pub fn elements(&self) -> impl Iterator<Item = &Self> {
        self.children.iter().filter_map(|child| match child {
            Node::Element(element) => Some(element),
            Node::Text(_) => None,
        })
    }

    /// The nearest elements of a name below this one, in any namespace when the name has none.
    pub fn find<'a>(&'a self, name: &str) -> Vec<&'a Self> {
        fn walk<'a>(element: &'a Element, name: &str, found: &mut Vec<&'a Element>) {
            for child in element.elements() {
                let local = child.name.rsplit(':').next().unwrap_or_default();
                if child.name == name || local == name {
                    found.push(child);
                } else {
                    walk(child, name, found);
                }
            }
        }
        let mut found = Vec::new();
        walk(self, name, &mut found);
        found
    }

    pub fn first(&self, name: &str) -> Option<&Self> {
        self.find(name).into_iter().next()
    }

    /// `navLabelText`: what a heading or an entry of the contents says.
    pub fn text(&self) -> String {
        let mut out = String::new();
        self.write_text(&mut out);
        out
    }

    fn write_text(&self, out: &mut String) {
        match self.name.as_str() {
            "br" => return out.push(' '),
            "img" => {
                let alt = self.attr("alt").filter(|alt| !alt.trim().is_empty());
                return out.push_str(alt.or_else(|| self.attr("title")).unwrap_or_default());
            }
            "math:annotation" | "math:annotation-xml" | "rp" => return,
            _ => {}
        }
        // A reading above its characters follows them in brackets.
        let reading = self.name == "rt";
        if reading {
            out.push('(');
        }
        for child in &self.children {
            match child {
                Node::Text(text) => out.push_str(text),
                Node::Element(element) => element.write_text(out),
            }
        }
        if reading {
            out.push(')');
        }
    }
}

fn prefixed(uri: Option<&str>, name: &str) -> String {
    let known = |uri: &str| NAMESPACES.iter().find(|(known, _)| *known == uri);
    match uri.map(|uri| known(uri).map(|known| known.1)) {
        None => name.to_owned(),
        Some(Some(prefix)) => format!("{prefix}{name}"),
        Some(None) => format!("?:{name}"),
    }
}

/// XML as ebooks write it: a document type without its own declarations is passed over, and
/// HTML's named characters are known.
pub fn parse(source: &str) -> Result<Element, Failure> {
    let source = characters(&without_doctype(source)?);
    let document = xml::parse(&source)?;
    fn convert(node: roxmltree::Node) -> Option<Node> {
        if node.is_text() {
            return Some(Node::Text(node.text().unwrap_or_default().to_owned()));
        }
        if !node.is_element() {
            return None;
        }
        let attrs = node.attributes().map(|attr| {
            let name = match attr.namespace() {
                Some("http://www.w3.org/XML/1998/namespace") => format!("xml:{}", attr.name()),
                uri => prefixed(uri, attr.name()),
            };
            (name, attr.value().to_owned())
        });
        Some(Node::Element(Element {
            name: prefixed(node.tag_name().namespace(), node.tag_name().name()),
            attrs: attrs.collect(),
            children: node.children().filter_map(convert).collect(),
        }))
    }
    Ok(Element {
        children: document.root().children().filter_map(convert).collect(),
        ..Element::default()
    })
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

fn characters(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let length = rest[1..]
            .bytes()
            .take_while(u8::is_ascii_alphanumeric)
            .count();
        let name = rest.get(1..length + 2).filter(|name| name.ends_with(';'));
        let own = matches!(name, Some("amp;" | "lt;" | "gt;" | "quot;" | "apos;"));
        let known = name
            .filter(|_| !own)
            .and_then(|name| NAMED_ENTITIES.get(name));
        match known {
            Some((first, second)) if *first != 0 => {
                out.extend(
                    [*first, *second]
                        .iter()
                        .filter(|code| **code != 0)
                        .filter_map(|code| char::from_u32(*code)),
                );
                rest = &rest[length + 2..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A chapter that is not XML, read as a browser would.
pub fn parse_soup(source: &str) -> Result<Element, Failure> {
    if source.len() > MAX_SOUP {
        return Err(Failure::XmlInvalid);
    }
    fn convert(
        node: &markup5ever_rcdom::Node,
        depth: usize,
        count: &mut usize,
    ) -> Result<Option<Node>, Failure> {
        if depth > MAX_DEPTH {
            return Err(Failure::XmlTooDeep);
        }
        *count += 1;
        if *count > MAX_NODES {
            return Err(Failure::XmlTooMuchContent);
        }
        match &node.data {
            NodeData::Text { contents } => Ok(Some(Node::Text(contents.borrow().to_string()))),
            NodeData::Element { name, attrs, .. } => {
                let mut element = Element {
                    name: prefixed(Some(&name.ns), &name.local),
                    ..Element::default()
                };
                for attr in attrs.borrow().iter() {
                    let uri = Some(&*attr.name.ns).filter(|uri| !uri.is_empty());
                    let name = prefixed(uri, &attr.name.local);
                    element.attrs.push((name, attr.value.to_string()));
                }
                for child in node.children.borrow().iter() {
                    element.children.extend(convert(child, depth + 1, count)?);
                }
                Ok(Some(Node::Element(element)))
            }
            _ => Ok(None),
        }
    }
    let dom = parse_document(RcDom::default(), ParseOpts::default())
        .from_utf8()
        .one(source.as_bytes());
    let mut root = Element::default();
    let mut count = 0;
    for child in dom.document.children.borrow().iter() {
        root.children.extend(convert(child, 0, &mut count)?);
    }
    Ok(root)
}
