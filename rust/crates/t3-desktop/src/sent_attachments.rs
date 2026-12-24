//! The attachments of a sent message (`TimelineUserMessageRow.tsx`): images as media above the
//! bubble, files as cards.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Entity, FontWeight, ImageSource, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, div, img,
    px,
};
use serde_json::Value;
use t3_client::t3_protocol::common::ChatAttachment;
use t3_client::t3_protocol::thread::TurnItemBody;
use t3_preview::protocol::Kind;

use crate::attachment_view::{Item, OpenAttachments};
use crate::attachments::{self, Sent};
use crate::i18n::t;
use crate::prefs::dp;
use crate::preview::audio::{AudioSlot, Place};
use crate::session::{SessionHandle, ThreadModel};
use crate::theme::{Theme, radius};
use crate::ui::{Tipped, icon};

/// `USER_FILE_CARDS_FOLD_AT`.
const FOLD_AT: usize = 4;
/// `rounded-2xl` and the `rounded-*-md` of a corner that touches the bubble.
const ROUND: f32 = 16.;
const TIGHT: f32 = 6.;

#[derive(Clone)]
struct File {
    sent: Sent,
    pasted_text: bool,
}

/// A message's attachments, by how the timeline shows them.
pub struct SentAttachments {
    images: Vec<Sent>,
    videos: Vec<Sent>,
    files: Vec<File>,
    sounds: Vec<Sent>,
}

impl SentAttachments {
    pub fn new(attachments: &[ChatAttachment]) -> Self {
        let mut sorted = Self {
            images: Vec::new(),
            videos: Vec::new(),
            files: Vec::new(),
            sounds: Vec::new(),
        };
        for attachment in attachments {
            match attachment {
                ChatAttachment::Image(fields) => sorted.images.push(fields.into()),
                ChatAttachment::File(fields) if fields.mime_type.starts_with("video/") => {
                    sorted.videos.push(fields.into());
                }
                ChatAttachment::File(fields)
                    if crate::preview::kind_of(&fields.name, Some(&fields.mime_type))
                        == Some(Kind::Sound) =>
                {
                    sorted.sounds.push(fields.into());
                }
                ChatAttachment::File(fields) => sorted.files.push(File {
                    sent: fields.into(),
                    pasted_text: fields
                        .extra
                        .get("source")
                        .is_some_and(|source| source["_tag"] == "pasted-text"),
                }),
                ChatAttachment::Unknown(_) => {}
            }
        }
        sorted
    }

    pub fn has_media(&self) -> bool {
        !self.images.is_empty() || !self.videos.is_empty()
    }

    pub fn has_files(&self) -> bool {
        !self.files.is_empty()
    }

    pub fn has_sounds(&self) -> bool {
        !self.sounds.is_empty()
    }

    /// `audioOnly`: the message is nothing but sounds, each its own bubble.
    pub fn only_sounds(&self, text: &str, context: Option<&Value>) -> bool {
        self.has_sounds()
            && !self.has_media()
            && !self.has_files()
            && self.stand_alone(text, context)
    }

    pub fn sounds(&self, place: Place, cx: &App) -> gpui_kit::Div {
        let chips = self.sounds.iter().filter_map(|sound| {
            let item = Item::sent(false, sound.clone());
            let read = item.document(cx)?.read;
            Some(AudioSlot {
                id: format!("sound-{}", sound.id).into(),
                name: sound.name.clone(),
                place,
                read,
                open: Some(std::rc::Rc::new(move |_: &mut Window, cx: &mut App| {
                    show(vec![item.clone()], 0, cx);
                })),
            })
        });
        div().flex().flex_col().gap_1().max_w_full().children(chips)
    }

    /// Whether the message has no words of its own: nothing, or only references to its files.
    pub fn stand_alone(&self, text: &str, context: Option<&Value>) -> bool {
        if text.trim().is_empty() {
            return true;
        }
        if self.has_media() {
            return false;
        }
        let records = context
            .and_then(|context| context["records"].as_array())
            .map_or(&[][..], Vec::as_slice);
        let words = records
            .iter()
            .filter(|record| record["kind"] == "file")
            .filter_map(|record| record["contextId"].as_str())
            .fold(text.to_owned(), |text, id| {
                crate::chips::without_reference(&text, id)
            });
        words.trim().is_empty()
    }

    /// Images as one shape, videos beside them. `joined`: the bubble follows right below.
    pub fn media(&self, joined: bool, theme: &Theme) -> AnyElement {
        let corners = Corners {
            tl: ROUND,
            tr: ROUND,
            br: if joined { TIGHT } else { ROUND },
            bl: ROUND,
        };
        let cell = |index: usize, corners| self.cell(index, corners, theme);
        if !self.videos.is_empty() {
            let single = self.images.len() + self.videos.len() == 1;
            let round = Corners::all(ROUND);
            let tile = |child: AnyElement, corners: Corners| {
                div()
                    .relative()
                    .when_else(
                        single,
                        |tile| tile.w(dp(320.)).h(dp(240.)),
                        |tile| tile.w(dp(156.)).h(dp(117.)),
                    )
                    .child(child)
                    .child(edge(corners, theme))
            };
            return div()
                .flex()
                .flex_wrap()
                .gap_2()
                .w(dp(320.))
                .children((0..self.images.len()).map(|index| tile(cell(index, round), round)))
                .children(self.videos.iter().map(|video| {
                    let corners = if single { corners } else { round };
                    tile(video_tile(video, corners), corners)
                }))
                .into_any_element();
        }
        if self.images.len() == 1 {
            return div()
                .id(SharedString::from(format!("media-{}", self.images[0].id)))
                .relative()
                .max_w_full()
                .min_w(dp(96.))
                .cursor_pointer()
                .child(
                    corners.apply(
                        picture(&self.images[0], corners, true, theme)
                            .h(dp(192.))
                            .min_w(dp(96.))
                            .max_w_full()
                            .object_fit(ObjectFit::Contain),
                    ),
                )
                .child(edge(corners, theme))
                .on_click(self.open(0))
                .into_any_element();
        }
        let shape = corners
            .apply(div())
            .relative()
            .flex()
            .gap(px(1.))
            .w(dp(320.))
            .max_w_full()
            .bg(edge_color(theme));
        let none = Corners::all(0.);
        let (left, right) = (
            Corners {
                tl: ROUND,
                bl: ROUND,
                ..none
            },
            Corners {
                tl: 0.,
                bl: 0.,
                ..corners
            },
        );
        let shape = match self.images.len() {
            2 => shape
                .h(dp(192.))
                .child(div().flex_1().min_w_0().child(cell(0, left)))
                .child(div().flex_1().min_w_0().child(cell(1, right))),
            3 => shape
                .h(dp(192.))
                // `grid-cols-[3fr_2fr]` of the 319px beside the hairline.
                .child(div().w(dp(191.4)).min_w_0().child(cell(0, left)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(1.))
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .child(cell(1, Corners { br: 0., ..right })),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .child(cell(2, Corners { tr: 0., ..right })),
                        ),
                ),
            count => {
                let rows = count.div_ceil(2);
                shape.flex_col().children((0..rows).map(|row| {
                    let (first, last) = (row == 0, row + 1 == rows);
                    let pick = |on: bool, radius: f32| if on { radius } else { 0. };
                    let start = row * 2;
                    let odd = start + 1 == count;
                    div()
                        .flex()
                        .gap(px(1.))
                        .h(dp(96.))
                        .child(div().flex_1().min_w_0().child(cell(
                            start,
                            Corners {
                                tl: pick(first, corners.tl),
                                bl: pick(last, corners.bl),
                                tr: 0.,
                                br: pick(odd, corners.br),
                            },
                        )))
                        .when(!odd, |line| {
                            line.child(div().flex_1().min_w_0().child(cell(
                                start + 1,
                                Corners {
                                    tr: pick(first, corners.tr),
                                    br: pick(last, corners.br),
                                    tl: 0.,
                                    bl: 0.,
                                },
                            )))
                        })
                }))
            }
        };
        shape.child(edge(corners, theme)).into_any_element()
    }

    /// One image filling its cell, cropped.
    fn cell(&self, index: usize, corners: Corners, theme: &Theme) -> AnyElement {
        let sent = &self.images[index];
        corners
            .apply(div())
            .id(SharedString::from(format!("media-{}", sent.id)))
            .size_full()
            .overflow_hidden()
            .bg(theme.background)
            .cursor_pointer()
            .child(
                corners.apply(
                    picture(sent, corners, false, theme)
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                ),
            )
            .on_click(self.open(index))
            .into_any_element()
    }

    fn open(&self, index: usize) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + use<> {
        let images = self.images.clone();
        move |_, _, cx| {
            show(
                images
                    .iter()
                    .map(|image| Item::sent(true, image.clone()))
                    .collect(),
                index,
                cx,
            );
        }
    }

    /// The images of a queued message, small.
    pub fn thumbnails(&self, theme: &Theme) -> Option<gpui_kit::Div> {
        let corners = Corners::all(6.);
        (!self.images.is_empty()).then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .children((0..self.images.len()).map(|index| {
                    corners
                        .apply(div())
                        .size(dp(32.))
                        .border_1()
                        .border_color(theme.border.opacity(0.7))
                        .child(self.cell(index, Corners::all(5.), theme))
                }))
        })
    }

    /// `UserFileCards`. `joined`: the bubble follows, so the last card's corner tightens.
    pub fn cards(
        &self,
        id: &str,
        joined: bool,
        model: &Entity<ThreadModel>,
        expanded: bool,
        theme: &Theme,
    ) -> gpui_kit::Div {
        let foldable = self.files.len() > FOLD_AT;
        let shown = if foldable && !expanded {
            FOLD_AT - 1
        } else {
            self.files.len()
        };
        let toggle = foldable.then(|| {
            let (key, model, hover) = (fold_key(id), model.clone(), theme.accent);
            div()
                .id(SharedString::from(key.clone()))
                .flex()
                .items_center()
                .h(dp(24.))
                .px(dp(7.))
                .rounded(radius())
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(if expanded {
                    t("Show less").to_owned()
                } else {
                    tr!("Show {} more", _ = self.files.len() - shown)
                })
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| model.toggle(key.clone(), cx));
                })
        });
        div()
            .flex()
            .flex_col()
            .items_end()
            .gap_1()
            .children(
                self.files[..shown].iter().enumerate().map(|(index, file)| {
                    card(file, joined && !foldable && index + 1 == shown, theme)
                }),
            )
            .children(toggle)
    }

    /// A guest's attachments, which stay inside the guest's bubble.
    pub fn inline(&self, theme: &Theme) -> gpui_kit::Div {
        let corners = Corners::all(8.);
        let border = theme.border.opacity(0.8);
        let tile = |child: AnyElement| {
            corners
                .apply(div())
                .w(dp(101.))
                .h(dp(75.75))
                .border_1()
                .border_color(border)
                .child(child)
        };
        div()
            .flex()
            .flex_col()
            .when(self.has_media(), |column| {
                column.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .mb_2()
                        .max_w(dp(210.))
                        .children(
                            (0..self.images.len())
                                .map(|index| tile(self.cell(index, corners, theme))),
                        )
                        .children(
                            self.videos
                                .iter()
                                .map(|video| tile(video_tile(video, corners))),
                        ),
                )
            })
            .when(self.has_files(), |column| {
                column.child(
                    div().flex().flex_col().gap_1().mb_2().children(
                        self.files
                            .iter()
                            .map(|file| card(file, false, theme).bg(gpui_kit::transparent_black())),
                    ),
                )
            })
    }
}

pub fn fold_key(id: &str) -> String {
    format!("files:{id}")
}

fn show(items: Vec<Item>, index: usize, cx: &mut App) {
    let session = cx.global::<SessionHandle>().0.clone();
    session.update(cx, |_, cx| cx.emit(OpenAttachments { items, index }));
}

/// The attachments of the message that holds the context record, and the record's own.
fn referenced(context_id: &str, cx: &App) -> Option<(SentAttachments, String)> {
    let session = cx.global::<SessionHandle>().0.read(cx);
    let detail = session.thread.read(cx).detail.as_ref()?;
    detail.rows.iter().find_map(|row| {
        let TurnItemBody::UserMessage {
            attachments, extra, ..
        } = &row.item.body
        else {
            return None;
        };
        let record = extra
            .get("context")?
            .get("records")?
            .as_array()?
            .iter()
            .find(|record| record["contextId"] == context_id)?;
        let id = record["attachmentId"].as_str()?.to_owned();
        Some((SentAttachments::new(attachments), id))
    })
}

/// `userMessageFileLabel` for a chip: whether its file is a folded paste.
pub fn is_pasted_text(context_id: &str, cx: &App) -> bool {
    referenced(context_id, cx).is_some_and(|(sent, id)| {
        sent.files
            .iter()
            .any(|file| file.pasted_text && file.sent.id == id)
    })
}

/// Opens the attachment a chip in a sent message names, by its context record.
pub fn open_reference(context_id: &str, cx: &mut App) {
    let Some((sent, id)) = referenced(context_id, cx) else {
        return;
    };
    if let Some(index) = sent.images.iter().position(|image| image.id == id) {
        let images = sent.images.into_iter();
        show(
            images.map(|image| Item::sent(true, image)).collect(),
            index,
            cx,
        );
        return;
    }
    let file = sent
        .videos
        .into_iter()
        .chain(sent.files.into_iter().map(|file| file.sent))
        .find(|file| file.id == id);
    if let Some(file) = file {
        show(vec![Item::sent(false, file)], 0, cx);
    }
}

#[derive(Clone, Copy)]
struct Corners {
    tl: f32,
    tr: f32,
    br: f32,
    bl: f32,
}

impl Corners {
    fn all(radius: f32) -> Self {
        Self {
            tl: radius,
            tr: radius,
            br: radius,
            bl: radius,
        }
    }

    /// GPUI clips to the box, not to its corners, so each layer rounds itself.
    fn apply<E: Styled>(self, element: E) -> E {
        element
            .rounded_tl(px(self.tl))
            .rounded_tr(px(self.tr))
            .rounded_br(px(self.br))
            .rounded_bl(px(self.bl))
    }
}

fn edge_color(theme: &Theme) -> gpui_kit::Hsla {
    if theme.is_dark() {
        gpui_kit::white().opacity(0.12)
    } else {
        gpui_kit::black().opacity(0.09)
    }
}

/// `MEDIA_EDGE_CLASS_NAME`: a hairline over the media, so dark pictures keep an edge.
fn edge(corners: Corners, theme: &Theme) -> gpui_kit::Div {
    corners
        .apply(div())
        .absolute()
        .inset_0()
        .border_1()
        .border_color(edge_color(theme))
}

/// A sent image; its name stands in until the picture is there, or when it cannot be shown.
fn picture(sent: &Sent, corners: Corners, lone: bool, theme: &Theme) -> gpui_kit::Img {
    let source = sent.clone();
    let name = {
        let (name, background) = (sent.name.clone(), theme.background.opacity(0.7));
        let ink = theme.muted_foreground.opacity(0.7);
        move || {
            corners
                .apply(div())
                .flex()
                .items_center()
                .justify_center()
                .size_full()
                .when(lone, |name| name.w(dp(256.)).h(dp(192.)))
                .px_2()
                .py_3()
                .bg(background)
                .text_center()
                .text_size(dp(11.))
                .line_height(dp(16.))
                .text_color(ink)
                .child(name.clone())
                .into_any_element()
        }
    };
    img(ImageSource::Custom(std::sync::Arc::new(
        move |window, cx| attachments::picture(&source, window, cx),
    )))
    .with_loading(name.clone())
    .with_fallback(name)
}

fn video_tile(video: &Sent, corners: Corners) -> AnyElement {
    let item = Item::sent(false, video.clone());
    corners
        .apply(div())
        .id(SharedString::from(format!("media-{}", video.id)))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_1()
        .size_full()
        .bg(gpui_kit::black())
        .px_2()
        .text_size(dp(11.))
        .line_height(dp(16.))
        .text_color(gpui_kit::white().opacity(0.7))
        .cursor_pointer()
        .child(icon("play", dp(16.), gpui_kit::white()))
        .child(div().max_w_full().truncate().child(video.name.clone()))
        .on_click(move |_, _, cx| show(vec![item.clone()], 0, cx))
        .into_any_element()
}

/// `UserFileCard`.
fn card(file: &File, joined: bool, theme: &Theme) -> gpui_kit::Div {
    let label = if file.pasted_text {
        t("Pasted text").to_owned()
    } else {
        file.sent.name.clone()
    };
    let size = crate::settings::pages::diagnostics::bytes(file.sent.size as f64);
    let extension = file
        .sent
        .name
        .rsplit_once('.')
        .map(|(_, extension)| extension)
        .filter(|extension| {
            (1..=8).contains(&extension.len())
                && extension.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .map_or_else(
            || crate::i18n::meaning(0x799e_c087_e40f_686e, "File").to_owned(),
            str::to_ascii_uppercase,
        );
    let detail = if file.pasted_text {
        size
    } else {
        format!("{extension} · {size}")
    };
    let item = Item::sent(false, file.sent.clone());
    let (opened, group) = (
        item.clone(),
        SharedString::from(format!("card-{}", item.name)),
    );
    let hover = theme.accent;
    div()
        .flex()
        .w(dp(256.))
        .max_w_full()
        .items_center()
        .gap_1()
        .rounded(dp(ROUND))
        .when(joined, |card| card.rounded_br(dp(TIGHT)))
        .bg(theme.message_surface)
        .py_2()
        .pl_2()
        .pr_1()
        .text_color(theme.foreground)
        .child(
            div()
                .id(SharedString::from(format!("open-{}", file.sent.id)))
                .group(group.clone())
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_3()
                .cursor_pointer()
                .on_click(move |_, _, cx| show(vec![opened.clone()], 0, cx))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(dp(36.))
                        .rounded(radius())
                        .bg(theme.background.opacity(0.6))
                        .child(crate::file_icons::entry_icon(
                            &file.sent.name,
                            dp(16.),
                            theme,
                        )),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .line_height(dp(20.))
                                .font_weight(FontWeight::MEDIUM)
                                .group_hover(group, Styled::underline)
                                .child(label.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .line_height(dp(16.))
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        ),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!("download-{}", file.sent.id)))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(dp(24.))
                .rounded(radius())
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(icon("download", dp(14.), theme.muted_foreground))
                .tip(tr!("Download {label}", label))
                .on_click(move |_, _, cx| crate::attachment_view::save(&item, cx)),
        )
}
