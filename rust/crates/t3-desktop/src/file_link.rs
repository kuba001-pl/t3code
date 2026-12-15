//! Inline code that names a file (`src/module0.ts`, `./run.sh:12`) renders as the web's file
//! chip (`MarkdownFileLink`): the file's icon and its name in the mention accent, the full path
//! in a tooltip. Detection is the shared `INLINE_CODE_FILE_LINK_REGEX` the native clients use.
//!
//! The web opens the file in its preview panel on click; this client has no file preview yet,
//! so the chip shows the path but takes no click.

use std::sync::LazyLock;

use gpui_kit::component::text::{
    InlineElement, InlineRenderContext, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
    markdown_ast,
};
use gpui_kit::{
    App, InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Window, div, px, rgb,
};

use crate::ui::{icon, theme};

const NODE: &str = "t3-file-link";

/// `EXTENSIONLESS_FILE_NAMES` (`packages/shared/src/markdownLinks.ts`).
const EXTENSIONLESS: &str = "Makefile|makefile|GNUmakefile|Dockerfile|Containerfile|Justfile|justfile|\
Rakefile|Gemfile|Procfile|Brewfile|Caddyfile|Vagrantfile|Jenkinsfile|Podfile|Fastfile|BUILD|WORKSPACE|\
LICENSE|LICENCE|COPYING|NOTICE|AUTHORS|CONTRIBUTORS|CHANGELOG|README|CODEOWNERS";

/// `INLINE_CODE_FILE_LINK_REGEX` without its two lookaheads (the `regex` crate has none);
/// [`candidate`] checks those by hand.
static FILE_LINK: LazyLock<regex::Regex> = LazyLock::new(|| {
    let position = r"(?::\d+(?::\d+|-\d+)?|#[Ll]\d+(?:[Cc]\d+|-[Ll]?\d+)?)";
    let roots = "Users|home|tmp|var|etc|opt|mnt|Volumes|private|root|usr|bin|sbin|lib|lib64|srv|\
dev|proc|sys|run|boot|media|workspace|workspaces";
    let name = r"[\p{L}\p{M}\p{N}._$+@()\[\]-]";
    let bare = r"[\p{L}\p{M}\p{N}._$+()\[\]-]";
    regex::Regex::new(&format!(
        r"^(?:(?:\.{{1,2}}[\\/]|~[/\\]|/(?:{roots})/|[A-Za-z]:[\\/])[^\s`]+|(?:{name}+[\\/])+(?:{name}+\.[A-Za-z0-9_-]+|(?:{EXTENSIONLESS})){position}?|{bare}+\.[A-Za-z0-9_-]+{position})$"
    ))
    .expect("file link pattern")
});

static POSITION: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?::(\d+)(?::(\d+)|-(\d+))?|#[Ll](\d+)(?:[Cc](\d+)|-[Ll]?(\d+))?)$")
        .expect("position pattern")
});

struct FileRef {
    path: SharedString,
    label: SharedString,
}

/// The file an inline code span names, if it is one.
fn candidate(code: &str) -> Option<FileRef> {
    let code = code.trim();
    // `(?!\S*:\/\/)`: a URL is not a file; `~\\(?!\$\d)`: `~\$5` is escaped currency.
    if code.contains("://") || code.starts_with("~\\$") || !FILE_LINK.is_match(code) {
        return None;
    }
    let (path, line) = match POSITION.captures(code) {
        Some(found) => {
            let number = |index: usize| found.get(index).map(|m| m.as_str());
            let line = number(1).or(number(4));
            let column = number(2).or(number(5));
            let end = number(3).or(number(6));
            let suffix = line.map(|line| match (end, column) {
                (Some(end), _) => format!("L{line}–{end}"),
                (None, Some(column)) => format!("L{line}:C{column}"),
                (None, None) => format!("L{line}"),
            });
            (
                &code[..found.get(0).map_or(code.len(), |m| m.start())],
                suffix,
            )
        }
        None => (code, None),
    };
    let base = path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path);
    // `fileLinkLabel`: the name, then the line (the parent folder only disambiguates names a
    // message repeats, which this per-span renderer can't see).
    let label = match line {
        Some(line) => format!("{base} · {line}"),
        None => base.to_owned(),
    };
    Some(FileRef {
        path: path.to_owned().into(),
        label: label.into(),
    })
}

pub struct FileLinks;

impl MarkdownPlugin for FileLinks {
    fn name(&self) -> &str {
        NODE
    }

    fn parse(
        &self,
        node: &markdown_ast::Node,
        _: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let markdown_ast::Node::InlineCode(code) = node else {
            return None;
        };
        let file = candidate(&code.value)?;
        let text = file.label.clone();
        Some(MarkdownNode::new(NODE, file).text(text))
    }

    fn render(&self, node: &MarkdownNode, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = theme(cx);
        let dark = theme.is_dark();
        // `--context-chip-mention`, contrast-solved per theme by `themePalette.ts`.
        let ink = rgb(if dark { 0x0d_9a_b4 } else { 0x00_6d_80 });
        let Some(file) = node.data::<FileRef>() else {
            return div().child(node.as_text().to_owned()).into_any_element();
        };
        let (glyph, light, dark_color) = crate::file_icons::file_icon(&file.path);
        let path = file.path.clone();
        div()
            .id(SharedString::from(format!("file-link-{path}")))
            .flex()
            .items_center()
            .gap(px(2.8))
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(ink)
            .child(icon(
                glyph,
                px(14.),
                rgb(if dark { dark_color } else { light }).into(),
            ))
            .child(file.label.clone())
            .tooltip(crate::ui::tip(path))
            .into_any_element()
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        _: &InlineRenderContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        Some(InlineElement::new(self.render(node, window, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::candidate;

    fn label(code: &str) -> Option<String> {
        candidate(code).map(|file| file.label.to_string())
    }

    #[test]
    fn names_files_like_the_shared_pattern() {
        assert_eq!(label("src/module0.ts").as_deref(), Some("module0.ts"));
        assert_eq!(label("./run.sh:12").as_deref(), Some("run.sh · L12"));
        assert_eq!(label("a/b.rs#L3-L9").as_deref(), Some("b.rs · L3–9"));
        assert_eq!(label("docker/Dockerfile").as_deref(), Some("Dockerfile"));
        assert_eq!(label("main.rs:4:2").as_deref(), Some("main.rs · L4:C2"));
        for code in [
            "clamp",
            "sum",
            "module4",
            "https://a.dev/x.ts",
            "npm run dev",
            "main.rs",
        ] {
            assert!(candidate(code).is_none(), "{code}");
        }
    }
}
