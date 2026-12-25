//! Pictures in chat markdown (`ChatMarkdownImage`): a paragraph of nothing but images shows each
//! in its frame, and a click leafs through the pictures of the text it stands in.

use std::rc::Rc;

use gpui_kit::component::text::{MarkdownExtensions, MarkdownNode, markdown_ast};
use gpui_kit::{App, ParentElement, SharedString, Styled, div};
use t3_preview::protocol::Kind;

use crate::callouts::Fences;
use crate::pictures::{self, Source};
use crate::prefs::dp;
use crate::preview::audio::{AudioSlot, Open, Place};
use crate::preview::{ReadError, Reader};
use crate::session::{Selection, SessionHandle};
use crate::ui::theme;

const NODE: &str = "t3-pictures";
const MOST_IN_GALLERY: usize = 200;

#[derive(Clone)]
struct Picture {
    url: String,
    alt: String,
}

struct Pictures {
    lines: Vec<Vec<Picture>>,
    /// Every picture of the text, in order.
    gallery: Vec<Picture>,
    at: usize,
}

pub fn extend(extensions: MarkdownExtensions) -> MarkdownExtensions {
    extensions
        .block_parser(|node, cx| {
            let markdown_ast::Node::Paragraph(paragraph) = node else {
                return None;
            };
            let mut lines = vec![Vec::new()];
            for child in &paragraph.children {
                match child {
                    markdown_ast::Node::Image(image) if shows(&image.url) || sounds(&image.url) => {
                        lines.last_mut()?.push(Picture {
                            url: image.url.clone(),
                            alt: image.alt.clone(),
                        });
                    }
                    markdown_ast::Node::Text(text) if text.value.trim().is_empty() => {
                        if text.value.contains('\n') {
                            lines.push(Vec::new());
                        }
                    }
                    markdown_ast::Node::Break(_) => lines.push(Vec::new()),
                    _ => return None,
                }
            }
            lines.retain(|line| !line.is_empty());
            let first = lines.first()?.first()?.url.clone();
            let gallery = every_picture(cx.source());
            let source = cx.node_source(node).unwrap_or_default().to_owned();
            let alts: Vec<&str> = lines.iter().flatten().map(|of| of.alt.as_str()).collect();
            let text = alts.join(" ");
            Some(
                MarkdownNode::new(
                    NODE,
                    Pictures {
                        at: gallery.iter().position(|of| of.url == first).unwrap_or(0),
                        lines,
                        gallery,
                    },
                )
                .markdown(source + "\n\n")
                .text(text),
            )
        })
        .block_renderer(NODE, |node, window, cx| {
            let Some(shown) = node.data::<Pictures>() else {
                return div();
            };
            let theme = theme(cx).clone();
            let gallery: Vec<(Source, String)> = shown
                .gallery
                .iter()
                .filter_map(|of| Some((source_of(&of.url, cx)?, name(of))))
                .collect();
            let mut column = div().flex().flex_col().items_start().gap(dp(4.));
            let mut at = shown.at;
            for line in &shown.lines {
                let mut row = div()
                    .flex()
                    .flex_wrap()
                    .items_end()
                    .gap(dp(4.))
                    .max_w_full();
                for picture in line {
                    let source = source_of(&picture.url, cx);
                    if let Some(source) = source.as_ref().filter(|_| sounds(&picture.url)) {
                        row = row.child(sound(picture, source, cx));
                        continue;
                    }
                    let id = SharedString::from(format!("picture-{at}-{}", short(&picture.url)));
                    at += 1;
                    let (all, own) = (gallery.clone(), source.clone());
                    let alt = picture.alt.clone();
                    let open = move |cx: &mut App| {
                        let Some(own) = &own else { return };
                        let mut all = all.clone();
                        if !all.iter().any(|(of, _)| of == own) {
                            all = vec![(own.clone(), alt.clone())];
                        }
                        pictures::open(all, own, cx);
                    };
                    let source = source.as_ref();
                    row = row.child(pictures::framed(
                        id,
                        source,
                        &picture.alt,
                        480.,
                        open,
                        &theme,
                        window,
                        cx,
                    ));
                }
                column = column.child(row);
            }
            column
        })
}

/// A sound the text shows: its file opens in the panel, an address only plays.
fn sound(picture: &Picture, source: &Source, cx: &App) -> AudioSlot {
    let from = source.clone();
    let read: Reader = Rc::new(move |limit, cx| {
        let bytes = from.limited(limit as usize, cx);
        Box::pin(async move { bytes.await.map(Into::into).ok_or(ReadError::Unavailable) })
    });
    let path = picture.url.split(['?', '#']).next().unwrap_or_default();
    let name = path.rsplit(['/', '\\']).find(|part| !part.is_empty());
    let file = matches!(source, Source::Asset(..)).then(|| file_of(&picture.url, cx));
    AudioSlot {
        id: format!("sound-{}", short(&picture.url)).into(),
        name: name.unwrap_or("Audio").to_owned(),
        place: Place::Text,
        read,
        open: file.flatten().map(|file| {
            let open: Open = Rc::new(move |_, cx| crate::file_link::open(&file, cx));
            open
        }),
    }
}

fn sounds(url: &str) -> bool {
    crate::preview::kind_of(url.split(['?', '#']).next().unwrap_or(url), None) == Some(Kind::Sound)
}

fn name(picture: &Picture) -> String {
    let alt = picture.alt.trim();
    if alt.is_empty() { "image" } else { alt }.to_owned()
}

/// An embedded picture is its own address, too long for an id.
fn short(url: &str) -> &str {
    let most = url.len().min(80);
    url.get(..most).unwrap_or("")
}

/// Whether `url` is a picture as far as its name tells: a file is one only by its extension.
fn shows(url: &str) -> bool {
    names_picture(url) || (Source::address(url).is_some() && !names_sound_or_film(url))
}

fn extension(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase())
}

pub fn names_picture(url: &str) -> bool {
    matches!(
        extension(url).as_deref(),
        Some(
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "svg"
                | "bmp"
                | "ico"
                | "avif"
                | "tif"
                | "tiff"
        )
    )
}

fn names_sound_or_film(url: &str) -> bool {
    matches!(
        extension(url).as_deref(),
        Some("mp4" | "webm" | "mov" | "m4v" | "mp3" | "wav" | "m4a" | "ogg" | "opus" | "flac")
    )
}

/// `classifyMarkdownImageSource`, for the thread on screen.
pub fn source_of(url: &str, cx: &App) -> Option<Source> {
    if let Some(address) = Source::address(url) {
        return Some(address);
    }
    if url.starts_with(['#', '?']) {
        return None;
    }
    let session = cx.global::<SessionHandle>().0.read(cx);
    let Selection::Thread(thread) = &session.selection else {
        return None;
    };
    let file = file_of(url, cx)?;
    Some(Source::file(session.key, thread, &file))
}

/// The file on the thread's machine that a text names.
fn file_of(url: &str, cx: &App) -> Option<String> {
    let session = cx.global::<SessionHandle>().0.read(cx);
    let path = if url
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
    {
        url.to_owned()
    } else {
        crate::chips::link_file(url)?
    };
    let root = session.workspace_folder()?;
    let (file, _) = crate::work_log::image_file(&path, &root)?;
    Some(file)
}

/// The images `source` names outside code, for the gallery.
fn every_picture(source: &str) -> Vec<Picture> {
    let mut found = Vec::new();
    let mut fences = Fences::default();
    for line in source.lines() {
        if fences.holds(line) {
            continue;
        }
        let mut rest = line;
        while let Some(at) = rest.find("![") {
            rest = &rest[at + 2..];
            let Some((alt, after)) = rest.split_once("](") else {
                break;
            };
            let Some(end) = after.find(')') else { break };
            let destination = after[..end].trim();
            let url = match destination.strip_prefix('<') {
                Some(angled) => angled.split('>').next().unwrap_or(""),
                None => destination.split(char::is_whitespace).next().unwrap_or(""),
            };
            if shows(url) && found.len() < MOST_IN_GALLERY {
                found.push(Picture {
                    url: url.to_owned(),
                    alt: alt.to_owned(),
                });
            }
            rest = &after[end..];
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::{every_picture, shows};

    #[test]
    fn a_text_gives_its_pictures_in_order() {
        let text =
            "![a](one.png) and ![b](<two words.jpg> \"t\")\n```\n![c](no.png)\n```\n![v](v.mp4)";
        let urls: Vec<String> = every_picture(text).into_iter().map(|of| of.url).collect();
        assert_eq!(urls, ["one.png", "two words.jpg"]);
        assert!(shows("https://a.dev/badge") && !shows("notes.txt") && !shows("~/x"));
    }
}
