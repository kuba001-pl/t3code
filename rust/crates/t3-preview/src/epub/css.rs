//! The part of an ebook's style sheets that changes what its text says: slanted, bold, struck,
//! raised and hidden text, and where lines are lined up.

use super::tree::Element;

/// `addStyle`: how much of the sheets one chapter reads.
const MAX_RULES: usize = 20_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Look {
    pub italic: Option<bool>,
    pub bold: Option<bool>,
    pub underline: Option<bool>,
    pub strike: Option<bool>,
    pub hidden: Option<bool>,
    /// `sup` or `sub`.
    pub raised: Option<Option<bool>>,
    pub align: Option<&'static str>,
}

impl Look {
    fn read(declarations: &str) -> Self {
        let mut look = Self::default();
        for declaration in declarations.split(';') {
            let Some((name, value)) = declaration.split_once(':') else {
                continue;
            };
            let value = value.trim().to_ascii_lowercase();
            let value = value.trim_end_matches("!important").trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "font-style" => look.italic = Some(value != "normal"),
                "font-weight" => {
                    let heavy = value.parse::<f32>().map(|weight| weight >= 600.);
                    look.bold = Some(heavy.unwrap_or(value.starts_with("bold")));
                }
                "text-decoration" | "text-decoration-line" => {
                    look.underline = Some(value.contains("underline"));
                    look.strike = Some(value.contains("line-through"));
                }
                "display" => look.hidden = Some(value == "none"),
                "vertical-align" => {
                    look.raised = Some(match value {
                        "super" => Some(true),
                        "sub" => Some(false),
                        _ => None,
                    });
                }
                "text-align" => {
                    look.align = Some(match value {
                        "center" => "center",
                        "right" | "end" => "right",
                        _ => "left",
                    });
                }
                _ => {}
            }
        }
        look
    }

    /// This look with another laid over it.
    fn under(self, over: Self) -> Self {
        Self {
            italic: over.italic.or(self.italic),
            bold: over.bold.or(self.bold),
            underline: over.underline.or(self.underline),
            strike: over.strike.or(self.strike),
            hidden: over.hidden.or(self.hidden),
            raised: over.raised.or(self.raised),
            align: over.align.or(self.align),
        }
    }
}

struct Rule {
    tag: Option<String>,
    classes: Vec<String>,
    look: Look,
}

#[derive(Default)]
pub struct Sheets {
    rules: Vec<Rule>,
}

impl Sheets {
    /// Adds a sheet's rules for elements and classes. Rules for elements inside others, and
    /// those under a condition, are left out.
    pub fn add(&mut self, css: &str) {
        let css = without_comments(css);
        let mut rest = css.as_str();
        while let Some(open) = rest.find('{') {
            let prelude = rest[..open].rsplit([';', '}']).next().unwrap_or_default();
            let body = &rest[open + 1..];
            let Some(close) = closing(body) else {
                return;
            };
            rest = &body[close + 1..];
            if prelude.trim_start().starts_with('@') {
                continue;
            }
            let look = Look::read(&body[..close]);
            if look == Look::default() {
                continue;
            }
            for selector in prelude.split(',').filter_map(selector) {
                if self.rules.len() == MAX_RULES {
                    return;
                }
                let (tag, classes) = selector;
                self.rules.push(Rule { tag, classes, look });
            }
        }
    }

    pub fn look(&self, element: &Element) -> Look {
        let classes = element.attr("class").unwrap_or_default();
        let has = |class: &String| classes.split_whitespace().any(|own| own == class);
        let mut found: Vec<&Rule> = self
            .rules
            .iter()
            .filter(|rule| {
                rule.tag.as_ref().is_none_or(|tag| *tag == element.name)
                    && rule.classes.iter().all(has)
            })
            .collect();
        found.sort_by_key(|rule| (rule.classes.len(), rule.tag.is_some()));
        let sheets = found
            .into_iter()
            .fold(Look::default(), |look, rule| look.under(rule.look));
        match element.attr("style") {
            Some(own) => sheets.under(Look::read(own)),
            None => sheets,
        }
    }
}

fn without_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some((before, comment)) = rest.split_once("/*") {
        out.push_str(before);
        rest = comment.split_once("*/").map_or("", |(_, after)| after);
    }
    out.push_str(rest);
    out
}

/// Where the block that has just begun ends.
fn closing(body: &str) -> Option<usize> {
    let mut depth = 0;
    for (at, byte) in body.bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' if depth == 0 => return Some(at),
            b'}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// `p`, `.name` or `p.name.other`; nothing for a selector of another kind.
fn selector(selector: &str) -> Option<(Option<String>, Vec<String>)> {
    let selector = selector.trim();
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    if selector.is_empty() || !selector.bytes().all(plain) {
        return None;
    }
    let mut parts = selector.split('.');
    let tag = parts.next().filter(|tag| !tag.is_empty());
    let classes: Vec<String> = parts.map(str::to_owned).collect();
    Some((tag.map(str::to_ascii_lowercase), classes))
}
