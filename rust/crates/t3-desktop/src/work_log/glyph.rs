//! What stands before a line of the work log: the picture its tool came with (`ToolActivityIconView`),
//! or a named icon until there is one.

use gpui_kit::{App, Hsla, IntoElement as _, ParentElement as _, Styled as _, Window, div};
use serde_json::{Value, json};
use t3_client::t3_protocol::thread::TurnItem;
use url::Url;

use super::fields;
use crate::pictures::{self, Source};
use crate::prefs::dp;
use crate::session::Machine;
use crate::theme::Theme;
use crate::ui::icon;

#[derive(Clone)]
pub struct Picture {
    source: Source,
    /// An app's own icon has a margin, so it is drawn larger.
    app: bool,
}

/// `toolActivityFaviconUrl`.
fn favicon(website: &Value, dark: bool) -> Option<Source> {
    let page = website["pageUrl"].as_str().filter(|url| url.len() <= 4096);
    let page = page.and_then(|url| Url::parse(url).ok());
    let page = page.filter(|url| matches!(url.scheme(), "http" | "https"));
    let given = |name: &str| Source::address(website[name].as_str()?);
    let themed = || {
        let host = page.as_ref()?.host_str()?;
        let name = if dark { "favicon-dark" } else { "favicon" };
        (host == "github.com")
            .then(|| format!("https://github.githubassets.com/favicons/{name}.svg"))
            .and_then(|url| Source::address(&url))
    };
    let of_page = || Source::address(page.as_ref()?.join("/favicon.ico").ok()?.as_str());
    let first = if dark {
        given("faviconUrlDark").or_else(themed)
    } else {
        None
    };
    first
        .or_else(|| given("faviconUrl"))
        .or_else(themed)
        .or_else(of_page)
}

/// A `ToolActivityIcon` as the picture it stands for.
fn picture(activity: &Value, machine: &Machine, dark: bool) -> Option<Picture> {
    let source = match activity["_tag"].as_str()? {
        "website" => favicon(activity, dark)?,
        "themed-logo" => {
            let of_dark = activity["logoUrlDark"].as_str().filter(|_| dark);
            Source::address(of_dark.or_else(|| activity["logoUrl"].as_str())?)?
        }
        "native-app" => {
            let resource = json!({"_tag": "native-app-icon", "app": activity["app"]});
            return Some(Picture {
                source: Source::asset(machine.key, &resource),
                app: true,
            });
        }
        _ => return None,
    };
    Some(Picture { source, app: false })
}

fn source_key(item: &TurnItem) -> Option<&str> {
    fields(item).get("toolSource")?["key"].as_str()
}

/// The picture T3 found for the MCP server a call came from (`useMcpServerIcon`).
fn of_server(key: Option<&str>, machine: &Machine) -> Option<Picture> {
    let logo = machine.tool_server_icon(key?.strip_prefix("mcp:")?)?;
    let source = Source::address(logo)?;
    Some(Picture { source, app: false })
}

pub fn of(item: &TurnItem, machine: &Machine, dark: bool) -> Option<Picture> {
    let of = fields(item);
    let given = of
        .get("toolIcon")
        .filter(|icon| icon.is_object())
        .or_else(|| of.get("toolSource")?.get("icon"));
    match given {
        Some(given) => picture(given, machine, dark),
        None => of_server(source_key(item), machine),
    }
}

/// A group's: its first integration's, else its latest call's.
pub fn of_group(items: &[&TurnItem], machine: &Machine, dark: bool) -> Option<Picture> {
    fn own(item: &TurnItem) -> Option<&Value> {
        fields(item).get("toolIcon").filter(|icon| icon.is_object())
    }
    let primary = items.iter().find(|item| source_key(item).is_some());
    let key = primary.and_then(|item| source_key(item));
    let given = primary
        .and_then(|primary| {
            let same = items.iter().filter(|item| source_key(item) == key);
            let mut icons = same.filter_map(|item| own(item));
            icons
                .next()
                .or_else(|| fields(primary).get("toolSource")?.get("icon"))
        })
        .or_else(|| items.iter().rev().find_map(|item| own(item)));
    match given {
        Some(given) => picture(given, machine, dark),
        None => of_server(key, machine),
    }
}

/// The 24px slot at the start of a line.
pub struct Glyph {
    pub name: &'static str,
    pub ink: Hsla,
    pub picture: Option<Picture>,
}

impl From<(&'static str, Hsla)> for Glyph {
    fn from((name, ink): (&'static str, Hsla)) -> Self {
        Self {
            name,
            ink,
            picture: None,
        }
    }
}

impl Glyph {
    pub fn draw(&self, theme: &Theme, window: &mut Window, cx: &mut App) -> gpui_kit::Div {
        let drawn = self.picture.as_ref().and_then(|picture| {
            let size = dp(if picture.app { 20. } else { 16. });
            pictures::small(&picture.source, size, theme, window, cx)
        });
        let size = match &self.picture {
            Some(picture) if picture.app => 20.,
            _ => 16.,
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(24.))
            .child(drawn.unwrap_or_else(|| icon(self.name, dp(size), self.ink).into_any_element()))
    }
}
