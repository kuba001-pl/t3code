//! An XML 1.0 reader with the well-formedness rules and events of `saxes` 6 as the document
//! worker uses it (no namespace processing): line ends normalized, text reported at each markup
//! boundary (also outside the root), CDATA separately, attribute whitespace folded to spaces,
//! and any error ending the part.

use super::Stop;

pub trait Handler {
    fn open_tag(&mut self, name: &str, attributes: Vec<(String, String)>) -> Result<(), Stop>;
    fn close_tag(&mut self) -> Result<(), Stop>;
    fn text(&mut self, text: String) -> Result<(), Stop>;
    fn cdata(&mut self, text: String) -> Result<(), Stop>;
}

fn fail(message: &str) -> Stop {
    Stop::Fail(message.to_owned())
}

/// The XML 1.0 `Char` production.
pub fn is_char(c: u32) -> bool {
    matches!(c, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10_FFFF)
}

fn is_name_start(c: char) -> bool {
    matches!(c as u32,
        0x3A | 0x41..=0x5A | 0x5F | 0x61..=0x7A | 0xC0..=0xD6 | 0xD8..=0xF6 | 0xF8..=0x2FF
        | 0x370..=0x37D | 0x37F..=0x1FFF | 0x200C..=0x200D | 0x2070..=0x218F | 0x2C00..=0x2FEF
        | 0x3001..=0xD7FF | 0xF900..=0xFDCF | 0xFDF0..=0xFFFD | 0x10000..=0xEFFFF)
}

fn is_name_char(c: char) -> bool {
    is_name_start(c)
        || matches!(c as u32, 0x2D | 0x2E | 0x30..=0x39 | 0xB7 | 0x300..=0x36F | 0x203F..=0x2040)
}

pub fn is_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(is_name_start) && chars.all(is_name_char)
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

struct Reader<'a> {
    chars: Vec<char>,
    i: usize,
    entities: Option<&'a [(&'a str, &'a str)]>,
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.i).copied()
    }

    fn starts_with(&self, text: &str) -> bool {
        let mut index = self.i;
        for c in text.chars() {
            if self.chars.get(index) != Some(&c) {
                return false;
            }
            index += 1;
        }
        true
    }

    /// The next character with CR LF and CR read as LF.
    fn next_normalized(&mut self) -> Option<char> {
        let c = *self.chars.get(self.i)?;
        self.i += 1;
        if c == '\r' {
            if self.chars.get(self.i) == Some(&'\n') {
                self.i += 1;
            }
            return Some('\n');
        }
        Some(c)
    }

    fn skip_spaces(&mut self) {
        while self.peek().is_some_and(is_space) {
            self.i += 1;
        }
    }

    fn name(&mut self) -> String {
        let start = self.i;
        while self.peek().is_some_and(is_name_char) {
            self.i += 1;
        }
        self.chars[start..self.i].iter().collect()
    }

    /// `&...;` after the ampersand: the replacement text.
    fn entity(&mut self) -> Result<String, Stop> {
        let mut entity = String::new();
        loop {
            match self.next_normalized() {
                None => return Err(fail("unexpected end.")),
                Some(';') => break,
                Some(c) => entity.push(c),
            }
        }
        if entity.is_empty() {
            return Err(fail("empty entity name."));
        }
        if let Some(rest) = entity.strip_prefix('#') {
            let number = if let Some(hex) = rest.strip_prefix('x') {
                (!hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()))
                    .then(|| u32::from_str_radix(hex, 16).ok())
                    .flatten()
            } else {
                (!rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
                    .then(|| rest.parse::<u32>().ok())
                    .flatten()
            };
            return match number.filter(|n| is_char(*n)).and_then(char::from_u32) {
                Some(c) => Ok(c.to_string()),
                None => Err(fail("malformed character entity.")),
            };
        }
        let predefined = match entity.as_str() {
            "amp" => Some("&"),
            "lt" => Some("<"),
            "gt" => Some(">"),
            "quot" => Some("\""),
            "apos" => Some("'"),
            _ => None,
        };
        if let Some(value) = predefined {
            return Ok(value.to_owned());
        }
        if let Some(table) = self.entities
            && let Ok(index) = table.binary_search_by(|(name, _)| (*name).cmp(entity.as_str()))
        {
            return Ok(table[index].1.to_owned());
        }
        Err(fail(if is_name(&entity) {
            "undefined entity."
        } else {
            "disallowed character in entity name."
        }))
    }
}

/// Reads `source` into `handler`. `entities`: extra named references (EPUB's HTML ones).
pub fn parse(
    source: &str,
    entities: Option<&[(&str, &str)]>,
    handler: &mut impl Handler,
) -> Result<(), Stop> {
    if let Some(bad) = source.chars().find(|c| !is_char(*c as u32)) {
        let _ = bad;
        return Err(fail("disallowed character."));
    }
    let mut reader = Reader {
        chars: source.chars().collect(),
        i: 0,
        entities,
    };
    let mut tags: Vec<String> = Vec::new();
    let mut saw_root = false;
    let mut closed_root = false;
    let mut text = String::new();
    let mut text_non_space = false;
    // A leading BOM is skipped; leading whitespace is never reported and rules out a declaration.
    if reader.peek() == Some('\u{feff}') {
        reader.i += 1;
    }
    let begin = reader.i;
    reader.skip_spaces();
    let mut at_start = reader.i == begin;
    let mut brackets: u8 = 0;
    loop {
        let Some(c) = reader.peek() else {
            break;
        };
        if c != '<' {
            if c == '&' {
                reader.i += 1;
                text.push_str(&reader.entity()?);
                text_non_space = true;
                brackets = 0;
            } else {
                let c = reader.next_normalized().unwrap_or('\n');
                if !is_space(c) {
                    text_non_space = true;
                }
                text.push(c);
                if c == '>' && brackets >= 2 && !tags.is_empty() {
                    return Err(fail("the string \"]]>\" is disallowed in char data."));
                }
                brackets = if c == ']' { brackets.saturating_add(1) } else { 0 };
            }
            at_start = false;
            continue;
        }
        // Markup: the text so far is reported first.
        if tags.is_empty() && text_non_space && (!saw_root || closed_root) {
            return Err(fail("text data outside of root node."));
        }
        if !text.is_empty() {
            handler.text(std::mem::take(&mut text))?;
        }
        text_non_space = false;
        brackets = 0;
        let was_start = at_start;
        at_start = false;
        reader.i += 1;
        if reader.starts_with("!--") {
            reader.i += 3;
            loop {
                if reader.starts_with("--") {
                    reader.i += 2;
                    if reader.peek() == Some('>') {
                        reader.i += 1;
                        break;
                    }
                    return Err(fail("malformed comment."));
                }
                if reader.next_normalized().is_none() {
                    return Err(fail("unexpected end."));
                }
            }
        } else if reader.starts_with("![CDATA[") {
            if tags.is_empty() {
                return Err(fail("text data outside of root node."));
            }
            reader.i += 8;
            let mut data = String::new();
            loop {
                if reader.starts_with("]]>") {
                    reader.i += 3;
                    break;
                }
                match reader.next_normalized() {
                    Some(c) => data.push(c),
                    None => return Err(fail("unexpected end.")),
                }
            }
            handler.cdata(data)?;
        } else if reader.starts_with("!DOCTYPE") {
            if saw_root {
                return Err(fail("inappropriately located doctype declaration."));
            }
            reader.i += 8;
            let mut quote: Option<char> = None;
            let mut depth = 0usize;
            loop {
                let Some(c) = reader.next_normalized() else {
                    return Err(fail("unexpected end."));
                };
                match (quote, c) {
                    (Some(q), c) if c == q => quote = None,
                    (Some(_), _) => {}
                    (None, '"' | '\'') => quote = Some(c),
                    (None, '[') => depth += 1,
                    (None, ']') => depth = depth.saturating_sub(1),
                    (None, '>') if depth == 0 => break,
                    _ => {}
                }
            }
        } else if reader.peek() == Some('!') {
            return Err(fail("incorrect syntax."));
        } else if reader.peek() == Some('?') {
            reader.i += 1;
            let target = reader.name();
            if target.is_empty() {
                return Err(fail("processing instruction without a target."));
            }
            if target == "xml" && !was_start {
                return Err(fail(
                    "an XML declaration must be at the start of the document.",
                ));
            }
            loop {
                if reader.starts_with("?>") {
                    reader.i += 2;
                    break;
                }
                if reader.next_normalized().is_none() {
                    return Err(fail("unexpected end."));
                }
            }
        } else if reader.peek() == Some('/') {
            reader.i += 1;
            let name = reader.name();
            reader.skip_spaces();
            if reader.peek() != Some('>') {
                return Err(fail("disallowed character in closing tag."));
            }
            reader.i += 1;
            if name.is_empty() {
                return Err(fail("weird empty close tag."));
            }
            match tags.pop() {
                Some(open) if open == name => handler.close_tag()?,
                Some(_) => {
                    handler.close_tag()?;
                    return Err(fail("unexpected close tag."));
                }
                None => return Err(fail(&format!("unmatched closing tag: {name}."))),
            }
            if tags.is_empty() {
                closed_root = true;
            }
        } else {
            if !reader.peek().is_some_and(is_name_start) {
                return Err(fail("disallowed character in tag name."));
            }
            let name = reader.name();
            if tags.is_empty() && saw_root {
                return Err(fail("documents may contain only one root."));
            }
            let mut attributes: Vec<(String, String)> = Vec::new();
            let self_closing;
            loop {
                let had_space = reader.peek().is_some_and(is_space);
                reader.skip_spaces();
                match reader.peek() {
                    None => return Err(fail("unexpected end.")),
                    Some('>') => {
                        reader.i += 1;
                        self_closing = false;
                        break;
                    }
                    Some('/') => {
                        reader.i += 1;
                        if reader.peek() != Some('>') {
                            return Err(fail("forward-slash in opening tag not followed by >."));
                        }
                        reader.i += 1;
                        self_closing = true;
                        break;
                    }
                    Some(c) if is_name_start(c) => {
                        if !had_space {
                            return Err(fail("no whitespace between attributes."));
                        }
                        let attribute = reader.name();
                        reader.skip_spaces();
                        if reader.peek() != Some('=') {
                            return Err(fail("attribute without value."));
                        }
                        reader.i += 1;
                        reader.skip_spaces();
                        let quote = match reader.peek() {
                            Some(q @ ('"' | '\'')) => q,
                            _ => return Err(fail("unquoted attribute value.")),
                        };
                        reader.i += 1;
                        let mut value = String::new();
                        loop {
                            match reader.peek() {
                                None => return Err(fail("unexpected end.")),
                                Some(c) if c == quote => {
                                    reader.i += 1;
                                    break;
                                }
                                Some('&') => {
                                    reader.i += 1;
                                    value.push_str(&reader.entity()?);
                                }
                                Some('<') => return Err(fail("disallowed character.")),
                                Some(_) => {
                                    let c = reader.next_normalized().unwrap_or(' ');
                                    value.push(if matches!(c, '\n' | '\t') { ' ' } else { c });
                                }
                            }
                        }
                        if attributes.iter().any(|(existing, _)| *existing == attribute) {
                            return Err(fail(&format!("duplicate attribute: {attribute}.")));
                        }
                        attributes.push((attribute, value));
                    }
                    Some(_) => return Err(fail("disallowed character in attribute name.")),
                }
            }
            saw_root = true;
            handler.open_tag(&name, attributes)?;
            if self_closing {
                handler.close_tag()?;
                if tags.is_empty() {
                    closed_root = true;
                }
            } else {
                tags.push(name);
            }
        }
    }
    if tags.is_empty() && text_non_space && (!saw_root || closed_root) {
        return Err(fail("text data outside of root node."));
    }
    if !saw_root {
        return Err(fail("document must contain a root element."));
    }
    if !tags.is_empty() {
        return Err(fail("unclosed tag."));
    }
    if !text.is_empty() {
        handler.text(text)?;
    }
    Ok(())
}
