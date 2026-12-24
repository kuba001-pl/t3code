//! A span the model tagged as code: spoken symbols (`foo_bar`, `src/main.rs`, `--dry-run`) and
//! spoken identifiers (`useState`). Prose the model mislabels has no such syntax and stays.

use super::itn::{bare, code_mark, identifier, norm};
use super::text::has_inner_capital;

const SYMBOL_META_NOUNS: &[&str] = &[
    "badge",
    "badges",
    "button",
    "buttons",
    "char",
    "character",
    "characters",
    "chars",
    "command",
    "commands",
    "delimiter",
    "delimiters",
    "glyph",
    "glyphs",
    "icon",
    "icons",
    "key",
    "keys",
    "literal",
    "literals",
    "mark",
    "marks",
    "menu",
    "menus",
    "operator",
    "operators",
    "pill",
    "pills",
    "prefix",
    "prefixes",
    "prompt",
    "prompts",
    "separator",
    "separators",
    "shortcut",
    "shortcuts",
    "sign",
    "signs",
    "stroke",
    "strokes",
    "suffix",
    "suffixes",
    "symbol",
    "symbols",
    "syntax",
    "token",
    "tokens",
];
const SLASH_PROSE_MODIFIERS: &[&str] = &[
    "a",
    "an",
    "bare",
    "broken",
    "double",
    "duplicate",
    "extra",
    "leading",
    "literal",
    "missing",
    "my",
    "our",
    "random",
    "single",
    "stray",
    "that",
    "the",
    "these",
    "this",
    "those",
    "trailing",
    "unexpected",
    "weird",
    "your",
];
const PROSE_CAMEL_BLOCKLIST: &[&str] = &[
    "a",
    "already",
    "also",
    "although",
    "am",
    "an",
    "and",
    "are",
    "at",
    "be",
    "because",
    "been",
    "being",
    "but",
    "can",
    "could",
    "did",
    "do",
    "does",
    "even",
    "had",
    "have",
    "he",
    "her",
    "him",
    "his",
    "how",
    "i",
    "its",
    "just",
    "may",
    "me",
    "might",
    "must",
    "my",
    "no",
    "nor",
    "not",
    "only",
    "or",
    "our",
    "really",
    "shall",
    "she",
    "should",
    "so",
    "still",
    "that",
    "the",
    "their",
    "them",
    "these",
    "they",
    "this",
    "those",
    "though",
    "unless",
    "until",
    "us",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "whether",
    "which",
    "while",
    "who",
    "whom",
    "whose",
    "why",
    "will",
    "would",
    "yet",
    "you",
    "your",
];
const EXPLICIT_CAMEL_HEAD_BLOCKLIST: &[&str] = &[
    "a",
    "an",
    "and",
    "are",
    "because",
    "but",
    "could",
    "for",
    "if",
    "in",
    "of",
    "or",
    "should",
    "that",
    "the",
    "this",
    "versus",
    "vs",
    "was",
    "were",
    "when",
    "where",
    "which",
    "while",
    "will",
    "with",
    "without",
    "would",
];
const DOT_PROSE_NOUNS: &[&str] = &[
    "matrices",
    "matrix",
    "notation",
    "notations",
    "pitch",
    "plot",
    "plots",
    "product",
    "products",
];
const LEADING_DOT_ALLOWLIST: &[&str] = &[
    "bashrc",
    "cargo",
    "clangd",
    "config",
    "cpp",
    "css",
    "csv",
    "dockerignore",
    "editorconfig",
    "env",
    "eslintrc",
    "gguf",
    "git",
    "gitattributes",
    "github",
    "gitignore",
    "gitmodules",
    "go",
    "gz",
    "hpp",
    "htaccess",
    "html",
    "ini",
    "java",
    "js",
    "json",
    "jsx",
    "kt",
    "local",
    "lock",
    "log",
    "lua",
    "mailmap",
    "md",
    "mjs",
    "mp3",
    "mp4",
    "nix",
    "npmrc",
    "nvmrc",
    "onnx",
    "pdf",
    "php",
    "png",
    "prettierrc",
    "py",
    "rb",
    "rs",
    "rustfmt",
    "scss",
    "sh",
    "sql",
    "ssh",
    "svg",
    "swift",
    "tar",
    "toml",
    "ts",
    "tsx",
    "txt",
    "vimrc",
    "wasm",
    "wav",
    "webp",
    "xml",
    "yaml",
    "yml",
    "zig",
    "zip",
    "zshrc",
];
const REACT_HOOK_STEMS: &[&str] = &[
    "atom",
    "auth",
    "callback",
    "context",
    "debug",
    "deferred",
    "dispatch",
    "effect",
    "field",
    "focus",
    "form",
    "history",
    "hover",
    "id",
    "imperative",
    "knobs",
    "locale",
    "location",
    "memo",
    "motion",
    "mutation",
    "navigate",
    "optimistic",
    "params",
    "portal",
    "query",
    "reducer",
    "ref",
    "route",
    "router",
    "selector",
    "signal",
    "spring",
    "state",
    "store",
    "theme",
    "transition",
];
const CODE_SYMBOLS: &[(&str, &str)] = &[
    ("dot", "."),
    ("slash", "/"),
    ("backslash", "\\"),
    ("colon", ":"),
    ("dash", "-"),
    ("hyphen", "-"),
    ("minus", "-"),
    ("underscore", "_"),
    ("plus", "+"),
    ("hash", "#"),
    ("equals", "="),
    ("ampersand", "&"),
    ("tilde", "~"),
];

struct Word<'a> {
    raw: &'a str,
    lower: String,
}

/// `text` is lower case for matching; `cased` is what the joined code shows.
struct Piece {
    symbol: bool,
    text: String,
    cased: String,
}

fn pieces(words: &[Word]) -> Vec<Piece> {
    let has_slash = words.iter().any(|word| word.lower == "slash");
    let symbol = |text: &str| Piece {
        symbol: true,
        text: text.into(),
        cased: text.into(),
    };
    let mut pieces = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let word = words[i].lower.as_str();
        let next = words.get(i + 1).map(|word| word.lower.as_str());
        if word == "forward" && next == Some("slash") {
            pieces.push(symbol("/"));
            i += 1;
        } else if word == "colon" && next == Some("colon") {
            pieces.push(symbol("::"));
            i += 1;
        } else if i == 0 && word == "at" && has_slash {
            pieces.push(symbol("@"));
        } else if let Some((_, sign)) = CODE_SYMBOLS.iter().find(|(name, _)| *name == word) {
            pieces.push(symbol(sign));
        } else {
            let core = bare(words[i].raw);
            let tail = core.get(core.chars().next().map_or(0, char::len_utf8)..);
            // A capital on the first word is the start of the sentence, not the identifier.
            let sentence_case = i == 0 && tail.is_some_and(|tail| tail == tail.to_lowercase());
            pieces.push(Piece {
                symbol: false,
                text: word.into(),
                cased: if sentence_case { word } else { core }.into(),
            });
        }
        i += 1;
    }
    pieces
}

fn symbol_code(pieces: &[Piece]) -> Option<String> {
    let symbols = pieces.iter().filter(|piece| piece.symbol).count();
    if symbols == 0 || pieces.len() < 2 {
        return None;
    }
    let spelled = |a: &Piece, b: &Piece| {
        a.text.len() == 1 && (b.text.len() == 1 || b.text.bytes().all(|b| b.is_ascii_digit()))
    };
    if pieces
        .windows(2)
        .any(|pair| !pair[0].symbol && !pair[1].symbol && !spelled(&pair[0], &pair[1]))
    {
        return None;
    }
    let is = |piece: &Piece, sign: &str| piece.symbol && piece.text == sign;
    let word_in = |piece: &Piece, set: &[&str]| !piece.symbol && set.contains(&piece.text.as_str());
    if pieces
        .windows(2)
        .any(|pair| is(&pair[0], ".") && word_in(&pair[1], DOT_PROSE_NOUNS))
    {
        return None;
    }
    let embedded = pieces
        .iter()
        .any(|piece| !piece.symbol && code_mark(&piece.text));
    if !embedded
        && is(&pieces[0], ".")
        && !pieces[1].symbol
        && pieces[1].text.len() > 1
        && !word_in(&pieces[1], LEADING_DOT_ALLOWLIST)
    {
        return None;
    }
    if symbols == 1 && !embedded {
        if pieces.last().is_some_and(|piece| piece.symbol) {
            return None;
        }
        if let [first, second] = pieces
            && first.symbol
            && word_in(second, SYMBOL_META_NOUNS)
        {
            return None;
        }
        if let [first, second, third] = pieces
            && !first.symbol
            && second.symbol
            && !third.symbol
            && second.text != "_"
            && second.text != "::"
            && (word_in(third, SYMBOL_META_NOUNS)
                || (second.text == "/" && word_in(first, SLASH_PROSE_MODIFIERS))
                || (second.text == "."
                    && word_in(first, &["a", "an", "the", "these", "those"])))
        {
            return None;
        }
    }
    let joined: String = pieces.iter().map(|piece| piece.cased.as_str()).collect();
    code_mark(&joined).then_some(joined)
}

fn inner_capital(raw: &str) -> bool {
    has_inner_capital(bare(raw))
}

fn names_a_casing(words: &[Word]) -> bool {
    words.windows(2).any(|pair| {
        pair[1].lower == "case"
            && matches!(
                pair[0].lower.as_str(),
                "camel" | "snake" | "kebab" | "pascal" | "title" | "upper" | "lower"
            )
    })
}

fn lower_camel(words: &[Word]) -> String {
    let mut out = String::new();
    for (i, word) in words.iter().enumerate() {
        let inner = inner_capital(word.raw);
        let mut rest = if inner { bare(word.raw) } else { &word.lower }.chars();
        let Some(head) = rest.next() else { continue };
        if i > 0 {
            out.extend(head.to_uppercase());
        } else if inner {
            out.extend(head.to_lowercase());
        } else {
            out.push(head);
        }
        out.push_str(rest.as_str());
    }
    out
}

fn is_unprefixed_camel(words: &[Word]) -> bool {
    if !(2..=6).contains(&words.len())
        || !words.iter().all(|word| identifier(&word.lower))
        || names_a_casing(words)
        || words
            .iter()
            .any(|word| PROSE_CAMEL_BLOCKLIST.contains(&word.lower.as_str()))
        || words
            .iter()
            .enumerate()
            .any(|(i, word)| words[..i].iter().any(|before| before.lower == word.lower))
    {
        return false;
    }
    if words.iter().any(|word| inner_capital(word.raw)) {
        return true;
    }
    let lower: Vec<_> = words.iter().map(|word| word.lower.as_str()).collect();
    let tail = &lower[1..];
    match (lower[0], tail) {
        ("use", _) => {
            tail.iter().any(|word| REACT_HOOK_STEMS.contains(word))
                || matches!(tail, ["layout", "effect", ..] | ["local" | "session", "storage", ..])
        }
        ("get" | "set", [word]) => matches!(
            *word,
            "attribute" | "immediate" | "interval" | "item" | "property" | "state" | "timeout"
        ),
        (
            "get" | "find" | "fetch" | "load" | "select" | "query" | "delete" | "remove"
            | "lookup" | "filter" | "sort" | "group",
            _,
        ) if words.len() >= 4 => lower[2..lower.len() - 1].contains(&"by"),
        ("on" | "handle", [word]) => matches!(
            *word,
            "blur"
                | "change"
                | "click"
                | "close"
                | "focus"
                | "input"
                | "keydown"
                | "keypress"
                | "keyup"
                | "mousedown"
                | "mousemove"
                | "mouseup"
                | "press"
                | "submit"
        ),
        ("on" | "handle", [device, event]) => {
            matches!(*device, "key" | "mouse" | "pointer" | "touch")
                && matches!(*event, "down" | "enter" | "leave" | "move" | "press" | "up")
        }
        _ => false,
    }
}

/// "foo underscore bar" is `foo_bar`, "use state" is `useState`.
pub(crate) fn code(tokens: &[&str]) -> Option<String> {
    let words: Vec<_> = tokens
        .iter()
        .map(|raw| Word {
            raw,
            lower: norm(raw),
        })
        .filter(|word| !word.lower.is_empty())
        .collect();
    let pieces = pieces(&words);
    if let Some(joined) = symbol_code(&pieces) {
        return Some(joined);
    }
    if pieces.is_empty() || pieces.iter().any(|piece| piece.symbol) {
        return None;
    }
    let lower: Vec<_> = words.iter().map(|word| word.lower.as_str()).collect();
    let prefix = match lower[..] {
        ["camel", "case", ..] => 2,
        ["lower", "camel", "case", ..] => 3,
        ["camelcase", ..] => 1,
        _ => return is_unprefixed_camel(&words).then(|| lower_camel(&words)),
    };
    let rest = &words[prefix..];
    ((2..=6).contains(&rest.len())
        && rest.iter().all(|word| identifier(&word.lower))
        && !names_a_casing(rest)
        && !EXPLICIT_CAMEL_HEAD_BLOCKLIST.contains(&rest[0].lower.as_str()))
    .then(|| lower_camel(rest))
}
