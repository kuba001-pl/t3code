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
    App, ClickEvent, InteractiveElement, IntoElement, Modifiers, MouseButton, ParentElement,
    Pixels, Point, SharedString, StatefulInteractiveElement, Styled, Window, div,
};

use crate::codex_directives::Template;
use crate::link_menu::Target;
use crate::prefs::dp;
use crate::session::SessionHandle;
use crate::ui::Tipped as _;
use crate::ui::theme;

mod lookup;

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
    /// As the message writes it, with its position.
    written: SharedString,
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
    FileRef {
        written: code.to_owned().into(),
        path: path.to_owned().into(),
        label: label.into(),
    }
}

/// Where a file a message names is on the thread's machine (`resolvePathLinkTarget`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub path: String,
    pub line: Option<usize>,
    column: Option<usize>,
}

impl Place {
    pub fn of(written: &str, root: &str) -> Self {
        let found = POSITION.captures(written);
        let number = |one: usize, other: usize| {
            let found = found.as_ref()?;
            let digits = found.get(one).or_else(|| found.get(other))?;
            digits.as_str().parse().ok().filter(|number| *number > 0)
        };
        let end = found.as_ref().and_then(|found| found.get(0));
        let path = &written[..end.map_or(written.len(), |end| end.start())];
        let drive = path.as_bytes().get(1) == Some(&b':');
        let path = if let Some(rest) = path.strip_prefix("~/") {
            home_of(root).map_or_else(|| path.to_owned(), |home| format!("{home}/{rest}"))
        } else if path.starts_with(['/', '\\']) || drive || root.is_empty() {
            path.to_owned()
        } else {
            let mut rest = path;
            while let Some(shorter) = rest.strip_prefix("./") {
                rest = shorter;
            }
            format!("{}/{rest}", root.trim_end_matches('/'))
        };
        Self {
            path,
            line: number(1, 4),
            column: number(2, 5),
        }
    }

    pub fn name(&self) -> &str {
        let path = self.path.trim_end_matches(['/', '\\']);
        path.rsplit(['/', '\\']).next().unwrap_or(path)
    }

    /// The path from the workspace's folder, for a file in it.
    pub fn inside(&self, root: &str) -> Option<&str> {
        let rest = self.path.strip_prefix(root.trim_end_matches('/'))?;
        rest.strip_prefix('/').filter(|_| !root.is_empty())
    }

    /// `path` with this place's position (`formatFilePathPosition`).
    pub fn at(&self, path: &str) -> String {
        match (self.line, self.column) {
            (Some(line), Some(column)) => format!("{path}:{line}:{column}"),
            (Some(line), None) => format!("{path}:{line}"),
            (None, _) => path.to_owned(),
        }
    }
}

/// `inferHomeFromCwd`.
fn home_of(root: &str) -> Option<String> {
    if root == "/root" || root.starts_with("/root/") {
        return Some("/root".into());
    }
    let mut parts = root.split('/').skip(1);
    let above = parts
        .next()
        .filter(|above| ["Users", "home"].contains(above))?;
    let user = parts.next().filter(|user| !user.is_empty())?;
    Some(format!("/{above}/{user}"))
}

/// Finds the file a message means, then goes on with where it is: a name alone, or a path from
/// a folder of the workspace, is looked for in the project.
pub fn locate(written: &str, cx: &mut App, then: impl FnOnce(Place, &mut App) + 'static) {
    let session = cx.global::<SessionHandle>().0.clone();
    let read = session.read(cx);
    let root = read.workspace_folder().unwrap_or_default();
    let place = Place::of(written, &root);
    let position = POSITION
        .find(written)
        .map_or(written.len(), |at| at.start());
    let named = written[..position].trim().to_owned();
    let client = read.client().filter(|_| lookup::may_be_elsewhere(&named));
    let Some(client) = client.cloned().filter(|_| !root.is_empty()) else {
        return then(place, cx);
    };
    let selection = read.selection.clone();
    let project = read.current_project(cx);
    let others = (read.shell.projects.iter())
        .filter(|other| Some(&other.id) != project.as_ref())
        .map(|other| other.workspace_root.clone())
        .filter(|other| *other != root)
        .collect();
    let found = crate::bridge::spawn(lookup::find(client, named, root, others));
    cx.spawn(async move |cx| {
        let found = found.await.flatten();
        cx.update(|cx| {
            // Another thread is on screen now, and has another panel.
            if session.read(cx).selection != selection {
                return;
            }
            let path = found.unwrap_or_else(|| place.path.clone());
            then(Place { path, ..place }, cx);
        });
    })
    .detach();
}

/// Shows a file in the right panel.
pub fn open(written: &str, cx: &mut App) {
    locate(written, cx, |place, cx| {
        let session = cx.global::<SessionHandle>().0.clone();
        session.update(cx, |session, cx| {
            let root = session.workspace_folder().unwrap_or_default();
            let path = place.inside(&root).unwrap_or(&place.path).to_owned();
            let line = place.line;
            cx.emit(OpenFileLink { path, line });
        });
    });
}

/// Opens a file in the preferred editor of the thread's machine, at its line.
pub fn edit(session: &gpui_kit::Entity<crate::session::Session>, place: &Place, cx: &mut App) {
    session.update(cx, |session, cx| {
        let Some(editor) = session.editor_choice(cx).preferred else {
            return;
        };
        let target = if editor == "file-manager" {
            place.path.clone()
        } else {
            place.at(&place.path)
        };
        let payload = serde_json::json!({ "cwd": target, "editor": editor });
        session.open_on_host(payload, crate::i18n::t("Unable to open file"), cx);
    });
}

/// A click on a file chip (`shouldOpenMarkdownFileLinkInEditor`): in the panel, or with the
/// platform's modifier in the editor.
pub fn pressed(written: &str, event: &ClickEvent, cx: &mut App) {
    let keys = event.modifiers();
    let elsewhere = if cfg!(target_os = "macos") {
        keys.platform && !keys.control
    } else {
        keys.control && !keys.platform
    };
    let session = cx.global::<SessionHandle>().0.clone();
    if !elsewhere || !session.read(cx).on_this_machine() {
        return open(written, cx);
    }
    locate(written, cx, move |place, cx| edit(&session, &place, cx));
}

pub fn menu(target: Target, at: Point<Pixels>, cx: &mut App) {
    let session = cx.global::<SessionHandle>().0.clone();
    session.update(cx, |_, cx| cx.emit(crate::link_menu::Open { target, at }));
}

/// `useOpenChangeRequestLink`: a pull request opens in the panel of the thread it is read in.
fn open_pull_request(url: &str, event: &ClickEvent, cx: &mut App) -> bool {
    let keys = event.modifiers();
    let external = keys.platform || keys.control || keys.shift || keys.alt;
    let setting = crate::settings::store::client_value("pullRequestLinksOpenInApp", cx);
    if external || event.is_middle_click() || setting == serde_json::Value::Bool(false) {
        return false;
    }
    let session = cx.global::<SessionHandle>().0.clone();
    let crate::session::Selection::Thread(thread_id) = session.read(cx).selection.clone() else {
        return false;
    };
    if crate::pr_detail::PrRef::from_url("", url).is_none() {
        return false;
    }
    let url = url.to_owned();
    session.update(cx, |_, cx| {
        cx.emit(crate::session::OpenPullRequest { thread_id, url });
    });
    true
}

/// A click on a link in a message: a file opens in the panel, anything else as a page.
pub fn follow(url: &str, event: &ClickEvent, cx: &mut App) {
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
    let page = url.starts_with("http://") || url.starts_with("https://");
    let Some(file) = file else {
        if event.is_right_click() {
            if page {
                menu(Target::Page(url.to_owned()), event.position(), cx);
            }
        } else if page
            && crate::chat_images::names_picture(url)
            && event.modifiers() == Modifiers::none()
        {
            if let Some(source) = crate::chat_images::source_of(url, cx) {
                let name = Place::of(url, "").name().to_owned();
                crate::pictures::open(vec![(source.clone(), name)], &source, cx);
            }
        } else if url.contains(':') && !open_pull_request(url, event, cx) {
            cx.open_url(url);
        }
        return;
    };
    if event.is_right_click() {
        menu(Target::File(file), event.position(), cx);
    } else {
        pressed(&file, event, cx);
    }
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
                if let Some(template) = Template::parse(&link.url) {
                    let says = template.plain();
                    return Some(MarkdownNode::new(NODE, template).text(says));
                }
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
        if let Some(template) = node.data::<Template>() {
            return crate::codex_directives::card(template, theme, cx);
        }
        let Some(file) = node.data::<FileRef>() else {
            return div().child(node.as_text().to_owned()).into_any_element();
        };
        let ink = crate::chips::ink_of(&file.path, theme);
        let written = file.written.clone();
        let root = cx.global::<SessionHandle>().0.read(cx).workspace_folder();
        let place = Place::of(&written, &root.unwrap_or_default());
        div()
            .id(SharedString::from(format!("file-link-{written}")))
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
                let written = written.clone();
                move |event, _, cx| {
                    cx.stop_propagation();
                    pressed(&written, event, cx);
                }
            })
            .on_mouse_down(MouseButton::Right, move |event, _, cx| {
                cx.stop_propagation();
                menu(Target::File(written.to_string()), event.position, cx);
            })
            .tip(place.at(&place.path))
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
    use super::{Place, candidate};

    fn label(code: &str) -> Option<String> {
        candidate(code).map(|file| file.label.to_string())
    }

    #[test]
    fn places_files_on_the_machine() {
        let at = |written: &str| {
            let place = Place::of(written, "/home/me/app");
            place.at(&place.path)
        };
        assert_eq!(at("./src/a.rs:4:2"), "/home/me/app/src/a.rs:4:2");
        assert_eq!(at("src/a.rs#L3-L9"), "/home/me/app/src/a.rs:3");
        assert_eq!(at("~/notes.md"), "/home/me/notes.md");
        assert_eq!(at("/etc/hosts"), "/etc/hosts");
        let place = Place::of("src/a.rs:4", "/home/me/app/");
        assert_eq!(place.inside("/home/me/app/"), Some("src/a.rs"));
        assert_eq!(place.inside("/home/me/ap"), None);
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
