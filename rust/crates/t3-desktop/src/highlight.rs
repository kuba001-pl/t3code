//! Syntax highlighting for chat code blocks and the diff panel: one syntax set (bat's grammars,
//! through two-face) compiled lazily with Oniguruma, the regex engine the web's Shiki runs.
//!
//! Oniguruma rather than gpui-component's fancy-regex: a grammar's regexes compile on first use,
//! and under fancy-regex the TypeScript grammar alone cost ~98 MB and ~1 s; under Oniguruma it is
//! ~7 MB and ~50 ms (`evidence/gpui-diff/perf/hlprobe-fancy-vs-onig.txt`). The set is shared: code
//! blocks reach it through the text-view defaults [`install`] replaces, so gpui-component's own
//! copy of the set never loads.
//!
//! Scopes map onto the highlight names of the app's palette (`assets/themes`), the mapping
//! gpui-component's syntect backend uses, except that TypeScript's `meta.brace.*` (its parens and
//! brackets) colour as punctuation like Shiki's `pierre` theme instead of falling to the text colour.

use std::{collections::HashMap, ops::Range, sync::LazyLock};

use gpui_kit::base::input::HighlightStyleResolver;
use gpui_kit::{App, HighlightStyle};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// Highlight names over byte ranges, ordered and non-overlapping.
pub type Names = Vec<(Range<usize>, &'static str)>;

/// The syntax for a code fence's language, or `None` for plain text.
pub fn syntax_for_language(language: &str) -> Option<&'static SyntaxReference> {
    let syntaxes = &*SYNTAXES;
    let lower = language.trim().to_ascii_lowercase();
    let alias = match lower.as_str() {
        "" | "text" | "plaintext" | "txt" => return None,
        "shell" | "shellscript" | "zsh" | "console" => "bash",
        "csharp" | "c#" => "cs",
        "make" | "makefile" => "Makefile",
        "markdown" | "markdown_inline" => "md",
        "embedded_template" | "ejs" => "erb",
        "javascriptreact" => "jsx",
        "typescriptreact" => "tsx",
        "dockerfile" => "Dockerfile",
        "golang" => "go",
        "yml" => "yaml",
        "rs" => "rust",
        "py" => "python",
        other => other,
    };
    [language, lower.as_str(), alias]
        .into_iter()
        .find_map(|token| syntaxes.find_syntax_by_token(token))
        .filter(|syntax| syntax.name != "Plain Text")
}

/// The syntax for a file path: by full file name (`Makefile`), then by extension.
pub fn syntax_for_path(path: &str) -> Option<&'static SyntaxReference> {
    let syntaxes = &*SYNTAXES;
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if let Some(syntax) = syntaxes.find_syntax_by_extension(name) {
        return Some(syntax).filter(|syntax| syntax.name != "Plain Text");
    }
    let extension = name.rsplit_once('.').map(|(_, ext)| ext)?;
    syntax_for_language(extension)
}

/// Runs the grammar over `text` (one document) and keeps the spans that name a colour.
pub fn parse(syntax: &SyntaxReference, text: &str) -> Names {
    parse_names(syntax, text, false)
}

/// [`parse`], naming parameter declarations `variable.parameter` when `parameters` is set: the
/// file editor colours them, the diff leaves them in the text colour.
pub fn parse_names(syntax: &SyntaxReference, text: &str, parameters: bool) -> Names {
    let syntaxes = &*SYNTAXES;
    let mut parser = ParseState::new(syntax);
    let mut scopes = ScopeStack::new();
    let mut names = HashMap::<Scope, Option<&'static str>>::new();
    let mut highlights = Names::new();
    let mut offset = 0;
    // Python's grammar leaves names bare; the web's Highlights colour them as variables.
    let bare_names = syntax.name == "Python";
    let mut push = |range: Range<usize>, scopes: &ScopeStack, highlights: &mut Names| {
        if range.is_empty() {
            return;
        }
        // The innermost scope that names something wins: a string's quotes colour as the string.
        let name = scopes.scopes.iter().rev().find_map(|scope| {
            (*names.entry(*scope).or_insert_with(|| semantic_name(*scope)))
                .filter(|name| parameters || *name != "variable.parameter")
        });
        let mut add = |range: Range<usize>, name: &'static str| match highlights.last_mut() {
            Some((last, last_name)) if last.end == range.start && *last_name == name => {
                last.end = range.end;
            }
            _ => highlights.push((range, name)),
        };
        match name {
            Some(name) => add(range, name),
            None if bare_names && !scopes.scopes.iter().any(|scope| is_parameter(*scope)) => {
                for word in identifiers(&text[range.clone()]) {
                    add(range.start + word.start..range.start + word.end, "variable");
                }
            }
            None => {}
        }
    };
    for line in LinesWithEndings::from(text) {
        // A line the grammar cannot parse keeps the scopes it started with.
        if let Ok(operations) = parser.parse_line(line, syntaxes) {
            let mut cursor = 0;
            for (index, operation) in operations {
                push(offset + cursor..offset + index, &scopes, &mut highlights);
                let _ = scopes.apply(&operation);
                cursor = index;
            }
            push(
                offset + cursor..offset + line.len(),
                &scopes,
                &mut highlights,
            );
        }
        offset += line.len();
    }
    highlights
}

/// The editor's highlighter: reads the whole file again after each edit.
pub struct FileHighlighter {
    syntax: &'static SyntaxReference,
    names: Names,
    parameter: gpui_kit::Hsla,
}

impl FileHighlighter {
    /// `parameter` is the colour of a parameter's declaration, which the shared palette lacks.
    pub fn new(syntax: &'static SyntaxReference, parameter: gpui_kit::Hsla) -> Self {
        Self {
            syntax,
            names: Names::new(),
            parameter,
        }
    }
}

impl gpui_kit::base::input::InputHighlighter for FileHighlighter {
    fn language(&self) -> gpui_kit::SharedString {
        self.syntax.name.clone().into()
    }

    fn update(
        &mut self,
        _: Option<gpui_kit::base::input::InputEdit>,
        text: &gpui_kit::component::Rope,
        _: bool,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<gpui_kit::base::input::EditorState>,
    ) {
        self.names = parse_names(self.syntax, &text.to_string(), true);
    }

    fn styles(
        &self,
        range: &Range<usize>,
        resolver: &dyn HighlightStyleResolver,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let from = self
            .names
            .partition_point(|(name, _)| name.end <= range.start);
        let to = self
            .names
            .partition_point(|(name, _)| name.start < range.end);
        let mut runs = Vec::with_capacity((to - from) * 2 + 1);
        let mut cursor = range.start;
        for (name_range, name) in &self.names[from..to] {
            let (start, end) = (name_range.start.max(cursor), name_range.end.min(range.end));
            if cursor < start {
                runs.push((cursor..start, HighlightStyle::default()));
            }
            let style = if *name == "variable.parameter" {
                Some(HighlightStyle {
                    color: Some(self.parameter),
                    ..Default::default()
                })
            } else {
                resolver.style(name)
            };
            runs.push((start..end, style.unwrap_or_default()));
            cursor = end;
        }
        if cursor < range.end {
            runs.push((cursor..range.end, HighlightStyle::default()));
        }
        runs
    }

    fn fold_ranges(&self, _: &gpui_kit::component::Rope) -> Vec<gpui_kit::base::input::FoldRange> {
        Vec::new()
    }
}

/// Gap-free style runs for `0..len` from `names`, resolved against a palette.
pub fn resolve(
    names: &[(Range<usize>, &'static str)],
    len: usize,
    resolver: &dyn HighlightStyleResolver,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut runs = Vec::with_capacity(names.len() * 2 + 1);
    let mut cursor = 0;
    for (range, name) in names {
        let start = range.start.max(cursor);
        let end = range.end.min(len);
        if start >= end {
            continue;
        }
        if cursor < start {
            runs.push((cursor..start, HighlightStyle::default()));
        }
        runs.push((start..end, resolver.style(name).unwrap_or_default()));
        cursor = end;
    }
    if cursor < len {
        runs.push((cursor..len, HighlightStyle::default()));
    }
    runs
}

/// Identifier runs (`[A-Za-z_][A-Za-z0-9_]*`) in `text`.
fn identifiers(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let c = bytes[index];
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            out.push(start..index);
        } else {
            index += 1;
        }
    }
    out
}

fn is_parameter(scope: Scope) -> bool {
    scope.build_string().starts_with("variable.parameter")
}

/// Points every text view's fenced code at this module (after each theme change, which
/// reinstalls gpui-component's defaults with its own highlighter).
pub fn install(cx: &mut App) {
    use gpui_kit::base::TextViewDefaults;
    let palette = gpui_kit::component::ActiveTheme::theme(cx)
        .highlight_theme
        .clone();
    let defaults = TextViewDefaults::global(cx).with_code_block_highlighter(move |block| {
        let Some(syntax) = block
            .lang()
            .and_then(|lang| syntax_for_language(lang.as_ref()))
        else {
            return Vec::new();
        };
        let code = block.code();
        resolve(&parse(syntax, code.as_ref()), code.len(), palette.as_ref())
    });
    defaults.install(cx);
}

/// The palette's highlight name for a TextMate scope, or `None` to let an enclosing scope decide.
fn semantic_name(scope: Scope) -> Option<&'static str> {
    let scope = scope.build_string();
    let is = |prefix: &str| {
        scope == prefix
            || scope
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('.'))
    };
    let name = if is("meta.brace") {
        // TypeScript's `( ) [ ]`: Shiki's pierre theme paints them as punctuation.
        "punctuation.bracket"
    } else if is("punctuation.definition.template-expression") {
        // `${` and `}` in a template literal, which the web's Highlights capture as special.
        "punctuation.special"
    } else if is("meta.object-literal.key") {
        "property"
    } else if is("variable.parameter") {
        "variable.parameter"
    } else if is("punctuation.separator.annotation.result") {
        // Python's `->`.
        "operator"
    } else if is("keyword.operator.expression") || is("keyword.operator.new") {
        // `typeof`, `new`, `in`: keywords in the web's palette, not operators.
        "keyword"
    } else if is("punctuation.definition.string")
        || is("punctuation.definition.comment")
        || is("invalid")
        || is("meta")
        || is("source")
        || is("text")
    {
        return None;
    } else if is("comment.block.documentation") || is("comment.line.documentation") {
        "comment.doc"
    } else if is("comment") {
        "comment"
    } else if is("constant.character.escape") {
        "string.escape"
    } else if is("string.regexp") {
        "string.regex"
    } else if is("string") {
        "string"
    } else if is("constant.numeric") {
        "number"
    } else if is("constant.language.boolean") {
        "boolean"
    } else if is("constant") || is("support.constant") || is("entity.name.constant") {
        "constant"
    } else if is("keyword.operator") {
        "operator"
    } else if is("keyword.control.import") || is("meta.preprocessor") {
        "preproc"
    } else if is("keyword") || is("storage.modifier") {
        "keyword"
    } else if is("storage.type") {
        // `fn`, `class` and `let` are declarations, `int` and `bool` are types.
        const DECLARATIONS: [&str; 13] = [
            "class",
            "enum",
            "function",
            "impl",
            "interface",
            "module",
            "namespace",
            "struct",
            "trait",
            "type",
            "let",
            "var",
            "const",
        ];
        if DECLARATIONS.iter().any(|word| scope.contains(word)) {
            "keyword"
        } else {
            "type"
        }
    } else if is("entity.name.function")
        || is("support.function")
        || is("variable.function")
        || is("meta.function-call")
    {
        "function"
    } else if is("entity.name.type")
        || is("entity.name.class")
        || is("entity.name.struct")
        || is("entity.name.enum")
        || is("entity.name.trait")
        || is("entity.name.interface")
        || is("entity.other.inherited-class")
        || is("support.type")
        || is("support.class")
    {
        "type"
    } else if is("entity.name.tag") {
        "tag"
    } else if is("entity.other.attribute-name") {
        "attribute"
    } else if is("entity.name.label") {
        "label"
    } else if is("entity.name.section") || is("markup.heading") {
        "title"
    } else if is("variable.language") {
        "variable.special"
    } else if is("variable.other.member")
        || is("variable.other.property")
        || is("support.variable.property")
        || is("meta.mapping.key")
    {
        "property"
    } else if is("variable") {
        "variable"
    } else if is("markup.bold") {
        "emphasis.strong"
    } else if is("markup.italic") {
        "emphasis"
    } else if is("markup.underline.link") {
        "link_uri"
    } else if is("markup.raw") {
        "text.literal"
    } else if is("markup.list") {
        "punctuation.list_marker"
    } else if is("punctuation.section") || is("punctuation.definition.block") {
        "punctuation.bracket"
    } else if is("punctuation.separator") || is("punctuation.terminator") {
        "punctuation.delimiter"
    } else if is("punctuation") {
        "punctuation"
    } else {
        return None;
    };
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(lang: &str, code: &str) -> Vec<(String, &'static str)> {
        let syntax = syntax_for_language(lang).expect("syntax");
        parse(syntax, code)
            .into_iter()
            .map(|(range, name)| (code[range].to_owned(), name))
            .collect()
    }

    #[test]
    fn typescript_parens_are_punctuation() {
        let names = named("ts", "foo(1);\n");
        assert!(names.contains(&("(".to_owned(), "punctuation.bracket")));
        assert!(names.contains(&("1".to_owned(), "number")));
        let names = named("ts", "const a = { key: 1 };\n");
        assert!(names.contains(&("key".to_owned(), "property")), "{names:?}");
    }

    #[test]
    fn python_names_are_variables() {
        let names = named("python", "with open(path) as handle:\n");
        assert!(names.contains(&("handle".to_owned(), "variable")));
        assert!(names.contains(&("with".to_owned(), "keyword")));
    }

    #[test]
    fn languages_and_paths_resolve() {
        for lang in [
            "typescript",
            "ts",
            "tsx",
            "rust",
            "python",
            "bash",
            "shell",
            "json",
        ] {
            assert!(syntax_for_language(lang).is_some(), "{lang}");
        }
        assert!(syntax_for_language("text").is_none());
        assert_eq!(syntax_for_path("src/lib/util.rs").unwrap().name, "Rust");
        assert_eq!(syntax_for_path("a/b/Makefile").unwrap().name, "Makefile");
        assert!(syntax_for_path("notes.unknownext").is_none());
    }

    #[test]
    fn resolve_fills_gaps() {
        struct Palette;
        impl HighlightStyleResolver for Palette {
            fn style(&self, _: &str) -> Option<HighlightStyle> {
                Some(HighlightStyle::default())
            }
        }
        let runs = resolve(&[(2..4, "keyword")], 6, &Palette);
        let ranges: Vec<_> = runs.into_iter().map(|(range, _)| range).collect();
        assert_eq!(ranges, vec![0..2, 2..4, 4..6]);
    }
}
