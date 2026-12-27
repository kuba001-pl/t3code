//! The mark of the site a link in a message leads to (`MarkdownExternalLink.tsx`): the git host's
//! own, the site's favicon, or a globe.

use gpui_kit::component::text::{
    InlineElement, InlineRenderContext, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
    markdown_ast,
};
use gpui_kit::{App, IntoElement, ParentElement, Styled, Window, div};

use crate::pictures::Source;
use crate::prefs::dp;
use crate::ui::{host_mark, host_of_url, icon, theme};

const NODE: &str = "t3-link-icon";
/// The title of a link that a bare reference (`#12`, a commit, `@user`) became: it has no icon.
pub const AUTOLINK: &str = "autolink";
const SIZE: f32 = 14.;

struct Site {
    forge: Option<&'static str>,
    /// Where its favicon is asked for; `None` for an address nobody else should hear of.
    favicon: Option<Source>,
}

pub fn lead(node: &markdown_ast::Node, _: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
    let markdown_ast::Node::Link(link) = node else {
        return None;
    };
    if link.title.as_deref() == Some(AUTOLINK) {
        return None;
    }
    let url = url::Url::parse(&link.url).ok()?;
    if !matches!(url.scheme(), "http" | "https") || !link.children.iter().any(has_text) {
        return None;
    }
    let host = url.host_str()?;
    let forge = host_of_url(&link.url);
    let favicon = (forge.is_none() && is_public(host)).then(|| {
        Source::address(&format!(
            "https://www.google.com/s2/favicons?domain={host}&sz=32"
        ))
    });
    let site = Site {
        forge,
        favicon: favicon.flatten(),
    };
    Some(MarkdownNode::new(NODE, site))
}

/// `hastHasText`.
fn has_text(node: &markdown_ast::Node) -> bool {
    match node {
        markdown_ast::Node::Text(text) => !text.value.trim().is_empty(),
        markdown_ast::Node::InlineCode(code) => !code.value.trim().is_empty(),
        _ => (node.children().into_iter().flatten()).any(has_text),
    }
}

/// `isPublicFaviconHost`, but no address written in numbers is public.
fn is_public(host: &str) -> bool {
    const PRIVATE: [&str; 17] = [
        "localhost",
        "local",
        "home.arpa",
        "ts.net",
        "alt",
        "corp",
        "example",
        "home",
        "internal",
        "intranet",
        "invalid",
        "lan",
        "localdomain",
        "onion",
        "private",
        "test",
        "arpa",
    ];
    let host = host.strip_suffix('.').unwrap_or(host).to_lowercase();
    let ends_in = |suffix: &&str| {
        host.strip_suffix(suffix)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    };
    let mut labels = host.split('.');
    host.contains('.')
        && !host.ends_with('.')
        && !host.starts_with('[')
        && host.parse::<std::net::Ipv4Addr>().is_err()
        && !PRIVATE.iter().any(ends_in)
        && !labels.any(|label| matches!(label, "corp" | "internal" | "intranet"))
}

pub struct LinkIcons;

impl MarkdownPlugin for LinkIcons {
    fn name(&self) -> &str {
        NODE
    }

    fn parse(&self, _: &markdown_ast::Node, _: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        None
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = theme(cx).clone();
        let ink = theme.info_foreground;
        let size = dp(SIZE);
        let site = node.data::<Site>();
        let forge = site.and_then(|site| site.forge);
        let favicon = site.and_then(|site| site.favicon.as_ref());
        let mark = match forge {
            Some(kind) => host_mark(kind, size, ink),
            None => favicon
                .and_then(|source| crate::pictures::favicon(source, size, window, cx))
                .unwrap_or_else(|| icon("globe", size, ink).into_any_element()),
        };
        // `ms-[0.25em] me-[0.2em]`
        div().pl(dp(3.5)).pr(dp(2.8)).child(mark)
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        _: &InlineRenderContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        let mark = self.render(node, window, cx);
        // `vertical-align: -0.125em`
        Some(InlineElement::new(mark).with_baseline(dp(SIZE - 1.75)))
    }
}

#[cfg(test)]
mod tests {
    use super::is_public;

    #[test]
    fn only_public_sites_are_asked_for_their_icon() {
        for host in ["t3.codes", "docs.rs.", "sub.example.com"] {
            assert!(is_public(host), "{host}");
        }
        for host in [
            "localhost",
            "nas.local",
            "192.168.0.4",
            "8.8.8.8",
            "[::1]",
            "box.tail1234.ts.net",
            "wiki.corp.acme.com",
            "build",
            "a..",
        ] {
            assert!(!is_public(host), "{host}");
        }
    }
}
