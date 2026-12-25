//! Lossless slices of a line: the leading white space, then each atom and its separator.
//! ASCII punctuation stays on its word, CJK characters and full-width punctuation are their own
//! atoms, dashes belong to the separator before them, and URLs, addresses and `--flags` are whole.

/// Em and en dash.
pub(crate) const DASHES: &str = "\u{2014}\u{2013}";

pub(crate) struct Atom<'a> {
    pub core: &'a str,
    pub separator: &'a str,
}

pub(crate) struct Atoms<'a> {
    pub leading: &'a str,
    pub items: Vec<Atom<'a>>,
}

pub(crate) fn is_cjk(c: char) -> bool {
    matches!(
        u32::from(c),
        0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xf900..=0xfaff
            | 0x20000..=0x323af
            | 0x3000..=0x303f
            | 0xff01..=0xff60
            | 0xffe0..=0xffee
    )
}

fn is_dash(c: char) -> bool {
    DASHES.contains(c)
}

pub(crate) fn atomize(text: &str) -> Atoms<'_> {
    let first = text.len() - text.trim_start().len();
    let mut items = Vec::new();
    let mut at = first;
    let mut end = first;
    let mut whole = false;
    while at < text.len() {
        let start = at;
        if at >= end {
            end = text[at..]
                .find(char::is_whitespace)
                .map_or(text.len(), |length| at + length);
            let token = &text[at..end];
            whole = token.contains("://") || token.contains('@');
        }
        if whole || text[at..].starts_with("--") {
            at = end;
        } else {
            let mut rest = text[at..end].char_indices();
            let single = rest.next().is_some_and(|(_, c)| is_cjk(c));
            let next = rest.find(|&(offset, c)| {
                single || is_cjk(c) || is_dash(c) || text[at + offset..].starts_with("--")
            });
            at = next.map_or(end, |(offset, _)| at + offset);
        }
        let core = at;
        while let Some(c) = text[at..].chars().next() {
            if c.is_whitespace() || is_dash(c) {
                at += c.len_utf8();
            } else if at == core && text[at..].starts_with("--") {
                at += 2;
            } else {
                break;
            }
        }
        items.push(Atom {
            core: &text[start..core],
            separator: &text[core..at],
        });
    }
    Atoms {
        leading: &text[..first],
        items,
    }
}

impl Atoms<'_> {
    /// What the tokenizer reads for each atom.
    pub fn words(&self) -> Vec<String> {
        self.items
            .iter()
            .map(|atom| format!("{}{}", atom.core, atom.separator.trim_end()))
            .collect()
    }
}
