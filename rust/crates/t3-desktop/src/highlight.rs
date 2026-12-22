//! Syntax highlighting for chat code blocks, diffs and files: the web's own lexers and palettes.
//!
//! `@pierre/highlights` is WebAssembly; the mobile app keeps it compiled to C
//! (`apps/mobile/modules/t3-highlights`), which `t3-highlights` links, so every surface gets the
//! tokens the web gets. `assets/themes` holds the web's two palettes, `pierre-dark` and
//! `t3-light`; a custom theme's `syntax` takes the place of theirs.

mod tables;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use gpui_kit::base::input::HighlightStyleResolver;
use gpui_kit::{App, FontStyle, FontWeight, HighlightStyle, Hsla};
use serde_json::Value;

/// Highlight names over byte ranges, ordered and non-overlapping.
pub type Names = Vec<(Range<usize>, &'static str)>;

/// `tokenizeMaxLineLength`: a line this long shows without colours.
const MAX_LINE: usize = 1000;

/// A language the lexers know, by their id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Syntax(u8);

fn find(table: &[(&str, u8)], key: &str) -> Option<Syntax> {
    table
        .binary_search_by_key(&key, |(name, _)| name)
        .ok()
        .map(|index| Syntax(table[index].1))
}

/// The language of a code fence, or `None` for plain text.
pub fn syntax_for_language(language: &str) -> Option<Syntax> {
    find(
        tables::LANGUAGES,
        match language {
            "gitignore" => "ini",
            language => language,
        },
    )
}

/// `getFiletypeFromFileName`: the whole name, then its last two extensions, then the last. An
/// extension in capitals counts as its lowercase one unless it has its own meaning (`.R`, `.P`).
pub fn syntax_for_path(path: &str) -> Option<Syntax> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    let compound = name
        .rmatch_indices('.')
        .nth(1)
        .map(|(at, _)| &name[at + 1..]);
    let lower = extension
        .filter(|extension| extension.chars().all(|c| !c.is_lowercase()))
        .map(str::to_lowercase);
    [Some(name), compound, extension, lower.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|key| find(tables::FILES, key))
}

/// Lexes `text` (one document) and names its tokens.
pub fn parse(syntax: Syntax, text: &str) -> Names {
    let mut names = Names::new();
    let mut chars = text.char_indices();
    // The byte offset of a UTF-16 one; the records only move forward.
    let mut units = 0;
    let mut byte = 0;
    let mut to_byte = |end: usize| {
        while units < end {
            match chars.next() {
                Some((at, c)) => {
                    units += c.len_utf16();
                    byte = at + c.len_utf8();
                }
                None => break,
            }
        }
        byte
    };
    let mut start = 0;
    let (mut line_start, mut line_first) = (0, 0);
    for record in t3_highlights::tokenize(syntax.0, text).chunks_exact(2) {
        let end = to_byte(record[0] as usize);
        if record[1] == u32::MAX {
            if start - line_start >= MAX_LINE {
                names.truncate(line_first);
            }
            (line_start, line_first) = (end, names.len());
        } else if let Some(name) = tables::TOKENS.get(record[1] as usize)
            && !text[start..end].trim().is_empty()
        {
            names.push((start..end, name));
        }
        start = end;
    }
    if start - line_start >= MAX_LINE {
        names.truncate(line_first);
    }
    names
}

/// A theme's code colours by token type.
pub struct Palette(HashMap<&'static str, HighlightStyle>);

impl Palette {
    /// `resolveThemeSyntax`: a token without a style of its own takes the nearest scope's.
    fn new(foreground: &str, syntax: &Value) -> Self {
        let ink = color(foreground);
        let styles = tables::TOKENS.iter().map(|token| {
            let mut style = HighlightStyle::default();
            let mut settings = None;
            let mut scope = *token;
            while !scope.is_empty() && style.color.is_none() {
                if let Some(found) = syntax[scope].as_object() {
                    settings.get_or_insert(found);
                    style.color = found.get("color").and_then(Value::as_str).and_then(color);
                }
                scope = scope.rsplit_once('.').map_or("", |(parent, _)| parent);
            }
            if let Some(settings) = settings {
                if settings.get("font_style").and_then(Value::as_str) == Some("italic") {
                    style.font_style = Some(FontStyle::Italic);
                }
                style.font_weight = settings
                    .get("font_weight")
                    .and_then(Value::as_f64)
                    .map(|weight| FontWeight(weight as f32));
            }
            style.color = style.color.or(ink);
            (*token, style)
        });
        Self(styles.collect())
    }

    pub fn builtin(dark: bool) -> Arc<Self> {
        static BUILTIN: LazyLock<[Arc<Palette>; 2]> = LazyLock::new(|| {
            [
                include_str!("../assets/themes/t3-light.json"),
                include_str!("../assets/themes/pierre-dark.json"),
            ]
            .map(|file| {
                let value: Value = serde_json::from_str(file).expect("a palette");
                let foreground = value["foreground"].as_str().unwrap_or_default();
                Arc::new(Palette::new(foreground, &value["syntax"]))
            })
        });
        BUILTIN[usize::from(dark)].clone()
    }

    /// `resolveDiffThemeName`: a custom theme's own colours replace the built-in ones entirely.
    fn custom(syntax: &Value, dark: bool) -> Arc<Self> {
        let foreground = syntax["foreground"]["color"].as_str();
        let ink = Self::builtin(dark).0["none"].color;
        let mut palette = Self::new(foreground.unwrap_or_default(), syntax);
        if foreground.is_none() {
            for style in palette.0.values_mut() {
                style.color = style.color.or(ink);
            }
        }
        Arc::new(palette)
    }
}

impl HighlightStyleResolver for Palette {
    fn style(&self, name: &str) -> Option<HighlightStyle> {
        self.0.get(name).copied()
    }
}

fn color(hex: &str) -> Option<Hsla> {
    let digits = hex.strip_prefix('#')?;
    let value = u32::from_str_radix(digits, 16).ok()?;
    match digits.len() {
        6 => Some(gpui_kit::rgb(value).into()),
        8 => Some(gpui_kit::rgba(value).into()),
        _ => None,
    }
}

thread_local! {
    static CURRENT: RefCell<Arc<Palette>> = RefCell::new(Palette::builtin(true));
}

/// The applied theme's palette, on the UI thread.
pub fn palette() -> Arc<Palette> {
    CURRENT.with_borrow(Arc::clone)
}

/// The editor's highlighter: reads the whole file again after each edit.
pub struct FileHighlighter {
    language: gpui_kit::SharedString,
    syntax: Syntax,
    names: Names,
}

impl FileHighlighter {
    pub fn new(language: &str, syntax: Syntax) -> Self {
        Self {
            language: language.to_owned().into(),
            syntax,
            names: Names::new(),
        }
    }
}

impl gpui_kit::base::input::InputHighlighter for FileHighlighter {
    fn language(&self) -> gpui_kit::SharedString {
        self.language.clone()
    }

    fn update(
        &mut self,
        _: Option<gpui_kit::base::input::InputEdit>,
        text: &gpui_kit::component::Rope,
        _: bool,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<gpui_kit::base::input::EditorState>,
    ) {
        self.names = parse(self.syntax, &text.to_string());
    }

    fn styles(
        &self,
        range: &Range<usize>,
        _: &dyn HighlightStyleResolver,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let palette = palette();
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
            runs.push((start..end, palette.style(name).unwrap_or_default()));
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
fn resolve(names: &Names, len: usize, palette: &Palette) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut runs = Vec::with_capacity(names.len() * 2 + 1);
    let mut cursor = 0;
    for (range, name) in names {
        if cursor < range.start {
            runs.push((cursor..range.start, HighlightStyle::default()));
        }
        runs.push((range.clone(), palette.style(name).unwrap_or_default()));
        cursor = range.end;
    }
    if cursor < len {
        runs.push((cursor..len, HighlightStyle::default()));
    }
    runs
}

/// Applies a theme's code colours, and points every text view's fenced code at this module (a
/// theme change reinstalls gpui-component's defaults with its own highlighter). `syntax` is a
/// custom theme's (`ThemeSyntax`).
pub fn install(dark: bool, syntax: Option<&Value>, cx: &mut App) {
    use gpui_kit::base::TextViewDefaults;
    let palette = syntax.map_or_else(
        || Palette::builtin(dark),
        |syntax| Palette::custom(syntax, dark),
    );
    CURRENT.set(palette.clone());
    let defaults = TextViewDefaults::global(cx).with_code_block_highlighter(move |block| {
        let Some(syntax) = block
            .lang()
            .and_then(|lang| syntax_for_language(lang.as_ref()))
        else {
            return Vec::new();
        };
        let code = block.code();
        resolve(&parse(syntax, code.as_ref()), code.len(), &palette)
    });
    defaults.install(cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `codeToTokens` of `@pierre/highlights` names in the same code.
    #[test]
    fn names_tokens_like_the_web() {
        let code = "// zażółć\nconst f = (p) => Schema.Struct({ key: \"😀\" });\n";
        let names: Vec<_> = parse(syntax_for_language("ts").unwrap(), code)
            .into_iter()
            .map(|(range, name)| (code[range].trim(), name))
            .collect();
        for expected in [
            ("// zażółć", "comment"),
            ("p", "variable.parameter"),
            ("=>", "operator"),
            ("Schema", "type"),
            ("\"😀\"", "string"),
        ] {
            assert!(names.contains(&expected), "{expected:?} in {names:?}");
        }
    }

    #[test]
    fn paths_find_their_language() {
        let same = |path: &str, language: &str| {
            assert_eq!(
                syntax_for_path(path),
                syntax_for_language(language),
                "{path}"
            );
        };
        same("src/lib/util.rs", "rust");
        same("a/b/Makefile", "make");
        same("views/page.blade.php", "blade");
        same("MAIN.PY", "python");
        assert_eq!(syntax_for_path("notes.unknownext"), None);
        assert_eq!(syntax_for_language("text"), None);
        for table in [tables::LANGUAGES, tables::FILES] {
            assert!(table.is_sorted_by_key(|(name, _)| *name));
        }
    }

    #[test]
    fn a_custom_palette_falls_back_by_scope() {
        let syntax = serde_json::json!({
            "keyword": {"color": "#112233", "font_style": "italic"},
            "foreground": {"color": "#445566"},
        });
        let palette = Palette::custom(&syntax, true);
        let style = palette.style("keyword.import").unwrap();
        assert_eq!(style.color, color("#112233"));
        assert_eq!(style.font_style, Some(FontStyle::Italic));
        assert_eq!(palette.style("string").unwrap().color, color("#445566"));
    }
}
