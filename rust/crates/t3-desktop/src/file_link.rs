//! Inline code that names a file (`src/module0.ts`, `./run.sh:12`) renders as the web's file
//! chip (`MarkdownFileLink`): the file's icon and its name in the mention accent, the full path
//! in a tooltip. Detection is the shared `INLINE_CODE_FILE_LINK_REGEX` the native clients use.
//! A click opens the file in the right panel, or outside the workspace in the editor.

use std::sync::LazyLock;

use gpui_kit::component::text::{
    InlineElement, InlineRenderContext, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
    markdown_ast,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, ClickEvent, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};

use crate::prefs::dp;
use crate::session::SessionHandle;
use crate::ui::Tipped as _;
use crate::ui::theme;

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

/// Asks the workspace to show a file a message names.
pub struct OpenFileLink {
    pub path: String,
    pub line: Option<usize>,
}

struct FileRef {
    path: SharedString,
    line: Option<usize>,
    label: SharedString,
}

/// The file an inline code span names, if it is one.
fn candidate(code: &str) -> Option<FileRef> {
    let code = code.trim();
    // `(?!\S*:\/\/)`: a URL is not a file; `~\\(?!\$\d)`: `~\$5` is escaped currency.
    if code.contains("://") || code.starts_with("~\\$") || !FILE_LINK.is_match(code) {
        return None;
    }
    Some(reference(code))
}

/// What a voice says of a file: its name, then the lines a chip shows after it.
pub type Spoken = (String, Vec<String>);

fn spoken(path: &str) -> Spoken {
    let found = POSITION.captures(path);
    let part = |index: usize| {
        let found = found.as_ref()?.get(index)?;
        Some(found.as_str().to_owned())
    };
    let line = part(1).or_else(|| part(4));
    let end = part(3).or_else(|| part(6));
    let at = found.as_ref().and_then(|found| found.get(0));
    let path = &path[..at.map_or(path.len(), |at| at.start())];
    let name = path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path);
    (name.to_owned(), line.into_iter().chain(end).collect())
}

pub fn spoken_code(code: &str) -> Option<Spoken> {
    candidate(code).map(|_| spoken(code.trim()))
}

pub fn spoken_link(label: &str, url: &str) -> Option<Spoken> {
    labelled(label, url)?;
    crate::chips::link_file(url).map(|path| spoken(&path))
}

/// A path with an optional position, and how its chip names it.
fn reference(code: &str) -> FileRef {
    let mut at = None;
    let (path, line) = match POSITION.captures(code) {
        Some(found) => {
            let number = |index: usize| found.get(index).map(|m| m.as_str());
            let line = number(1).or(number(4));
            at = line.and_then(|line| line.parse().ok());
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
    FileRef {
        path: path.to_owned().into(),
        line: at,
        label: label.into(),
    }
}

/// Shows `path` in the right panel.
pub fn open(path: &str, line: Option<usize>, cx: &mut App) {
    let session = cx.global::<SessionHandle>().0.clone();
    session.update(cx, |session, cx| {
        let root = session.workspace_folder().unwrap_or_default();
        let inside = path
            .strip_prefix(root.trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|_| !root.is_empty());
        let path = inside.unwrap_or(path);
        let path = path.strip_prefix("./").unwrap_or(path).to_owned();
        cx.emit(OpenFileLink { path, line });
    });
}

/// A click on a link in a message: a file opens in the panel, anything else as a page.
pub fn follow(url: &str, _: &ClickEvent, cx: &mut App) {
    let file = if url
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("file://"))
    {
        url::Url::parse(url)
            .ok()
            .and_then(|url| url.to_file_path().ok())
            .map(|path| path.to_string_lossy().into_owned())
    } else {
        crate::chips::link_file(url).filter(|path| !path.starts_with(['#', '?']))
    };
    let Some(file) = file else {
        if url.contains(':') {
            cx.open_url(url);
        }
        return;
    };
    let (path, line) = match POSITION.captures(&file) {
        Some(found) => {
            let line = found.get(1).or_else(|| found.get(4));
            let start = found.get(0).map_or(file.len(), |of| of.start());
            (
                &file[..start],
                line.and_then(|line| line.as_str().parse().ok()),
            )
        }
        None => (file.as_str(), None),
    };
    open(path, line, cx);
}

/// `isMarkdownFileLinkLabel` with the chip it makes: a link whose words are the file it leads to.
fn labelled(label: &str, url: &str) -> Option<FileRef> {
    let path = crate::chips::link_file(url).filter(|path| !path.starts_with(['#', '?']))?;
    let normal = |path: &str| {
        let path = path.replace('\\', "/");
        let path = path.strip_prefix("./").unwrap_or(&path);
        path.trim_end_matches('/').to_owned()
    };
    let split = |text: &str| {
        let at = POSITION.captures(text).and_then(|found| found.get(0));
        let at = at.map_or(text.len(), |found| found.start());
        (normal(&text[..at]), text[at..].to_owned())
    };
    let ((file, at), (named, said)) = (split(&path), split(label.trim()));
    let same = named.is_empty() || file == named || file.ends_with(&format!("/{named}"));
    let lines = said.is_empty() || line_of(&said) == line_of(&at);
    (same && lines).then(|| reference(&path))
}

fn line_of(position: &str) -> Option<usize> {
    let found = POSITION.captures(position)?;
    let line = found.get(1).or_else(|| found.get(4))?;
    line.as_str().parse().ok()
}

pub struct FileLinks {
    pub links: bool,
}

impl MarkdownPlugin for FileLinks {
    fn name(&self) -> &str {
        NODE
    }

    fn parse(
        &self,
        node: &markdown_ast::Node,
        _: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let file = match node {
            markdown_ast::Node::InlineCode(code) => candidate(&code.value)?,
            markdown_ast::Node::Link(link) if self.links => {
                let mut label = String::new();
                for child in &link.children {
                    match child {
                        markdown_ast::Node::Text(text) => label.push_str(&text.value),
                        markdown_ast::Node::InlineCode(code) => label.push_str(&code.value),
                        _ => return None,
                    }
                }
                labelled(&label, &link.url)?
            }
            _ => return None,
        };
        let text = file.label.clone();
        Some(MarkdownNode::new(NODE, file).text(text))
    }

    fn render(&self, node: &MarkdownNode, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = theme(cx);
        let Some(file) = node.data::<FileRef>() else {
            return div().child(node.as_text().to_owned()).into_any_element();
        };
        let ink = crate::chips::ink_of(&file.path, theme);
        let path = file.path.clone();
        div()
            .id(SharedString::from(format!("file-link-{path}")))
            .flex()
            .items_center()
            .gap(dp(2.8))
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(ink)
            .when_some(crate::find::tint(node.source_range(), cx), |chip, tint| {
                chip.bg(tint)
            })
            .child(crate::chips::file_glyph(&file.path, dp(14.), theme))
            .child(file.label.clone())
            .cursor_pointer()
            .on_click({
                let (path, line) = (path.clone(), file.line);
                move |_, _, cx| {
                    cx.stop_propagation();
                    open(&path, line, cx);
                }
            })
            .tip(path)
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
