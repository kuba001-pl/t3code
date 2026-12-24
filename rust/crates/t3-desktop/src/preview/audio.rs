//! `AudioPreview`: the browser's own controls for a sound (`mediaControls.css`), and the chip
//! that plays one inside a message.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, Bounds, Context, Div, Entity,
    EventEmitter, FocusHandle, Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Render, RenderOnce,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Subscription, Task, Window, canvas,
    deferred, div, px, rgb,
};

use super::document::{SYSTEM_FONTS, installed};
use super::player::{Failed, Player, Sound};
use super::worker::Worker;
use super::{ReadError, Reader, Save};
use crate::i18n::t;
use crate::prefs::dp;
use crate::ui::{Tipped, css_shadow, icon, theme};

const SPEEDS: [f64; 8] = [0.25, 0.5, 0.75, 1., 1.25, 1.5, 1.75, 2.];
/// The menu's button.
const MORE: usize = 4;
const VOLUME_TIME: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slider {
    Time,
    Volume,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Menu {
    Main,
    Speed,
}

pub struct AudioView {
    player: Entity<Player>,
    save: Option<Save>,
    volume_open: Option<bool>,
    menu: Option<Menu>,
    held: Option<Slider>,
    tracks: [Rc<Cell<Bounds<Pixels>>>; 2],
    /// The play button, the timeline, the volume, its button and the menu's.
    focus: [FocusHandle; 5],
    font: SharedString,
    _player: [Subscription; 2],
}

/// The sound cannot be played.
impl EventEmitter<Failed> for AudioView {}

/// `0:05`, as long as the whole sound's time needs.
fn clock(seconds: f64, whole: f64) -> String {
    let (at, whole) = (seconds.max(0.) as u64, whole as u64);
    let (hours, minutes, seconds) = (at / 3600, at / 60 % 60, at % 60);
    if whole >= 3600 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else if whole >= 600 {
        format!("{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// The controls' colours: `light-dark(…)`.
struct Inks {
    ink: Hsla,
    surface: Hsla,
    menu: Hsla,
    held: Hsla,
    hover: Hsla,
}

impl Inks {
    fn new(dark: bool) -> Self {
        let ink = if dark {
            gpui_kit::white()
        } else {
            gpui_kit::black()
        };
        let pick = |light: u32, night: u32| Hsla::from(rgb(if dark { night } else { light }));
        Self {
            ink,
            surface: pick(0xf1_f3f4, 0x3b_3b3b).opacity(if dark { 0.9 } else { 1. }),
            menu: pick(0xff_ffff, 0x3b_3b3b),
            held: pick(0xe0_e0e0, 0x54_5454),
            hover: Hsla::from(rgb(0x20_2124)).opacity(0.06),
        }
    }
}

impl AudioView {
    pub fn new(
        sound: Sound,
        worker: Rc<Worker>,
        save: Option<Save>,
        cx: &mut Context<Self>,
    ) -> Self {
        let player = cx.new(|_| Player::new(sound, worker));
        Self {
            _player: [
                cx.observe(&player, |_, _, cx| cx.notify()),
                cx.subscribe(&player, |_, _, _: &Failed, cx| cx.emit(Failed)),
            ],
            player,
            save,
            volume_open: None,
            menu: None,
            held: None,
            tracks: Default::default(),
            focus: std::array::from_fn(|_| cx.focus_handle()),
            font: installed(&SYSTEM_FONTS, cx),
        }
    }

    fn slide(&mut self, slider: Slider, at: Pixels, cx: &mut Context<Self>) {
        let track = self.tracks[slider as usize].get();
        let share = f32::from(at - track.left()) / f32::from(track.size.width).max(1.);
        let share = share.clamp(0., 1.);
        self.player.update(cx, |player, cx| match slider {
            Slider::Time => player.seek(f64::from(share) * player.duration(), cx),
            Slider::Volume => player.set_volume(share, cx),
        });
    }

    /// A range input's keys, which move it by a hundredth.
    fn slider_key(&self, slider: Slider, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let by = match event.keystroke.key.as_str() {
            "right" | "up" => 0.01,
            "left" | "down" => -0.01,
            "pageup" => 0.1,
            "pagedown" => -0.1,
            "home" => -1.,
            "end" => 1.,
            _ => return,
        };
        if event.keystroke.modifiers.modified() {
            return;
        }
        cx.stop_propagation();
        self.player.update(cx, |player, cx| match slider {
            Slider::Time => {
                let to = player.position() + by * player.duration();
                player.seek(to, cx);
            }
            Slider::Volume => player.set_volume(player.volume() + by as f32, cx),
        });
    }

    fn slider(&self, slider: Slider, share: f32, inks: &Inks, cx: &Context<Self>) -> Stateful<Div> {
        let focus = &self.focus[1 + slider as usize];
        let (id, group) = match slider {
            Slider::Time => ("audio-time", "audio-time"),
            Slider::Volume => ("audio-volume", "audio-volume"),
        };
        let place = self.tracks[slider as usize].clone();
        let ink = inks.ink.opacity(0.87);
        let halo = if inks.ink == gpui_kit::white() {
            gpui_kit::black()
        } else {
            gpui_kit::white()
        };
        let held = self.held == Some(slider);
        let thumb = div()
            .absolute()
            .top(px(-4.))
            .left(gpui_kit::relative(share))
            .ml(px(-6.))
            .size(px(12.))
            .rounded_full()
            .bg(ink)
            .shadow(vec![css_shadow(halo, 0., 10., 0.)])
            .when(!held, |thumb| {
                thumb
                    .opacity(0.)
                    .group_hover(group, |style| style.opacity(1.))
            });
        div()
            .id(id)
            .group(group)
            .track_focus(focus)
            .tab_index(0)
            .flex_1()
            .py(px(14.))
            .cursor_pointer()
            .on_key_down(cx.listener(move |this, event, _, cx| this.slider_key(slider, event, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.held = Some(slider);
                    this.slide(slider, event.position.x, cx);
                }),
            )
            .child(
                div()
                    .relative()
                    .h(px(4.))
                    .w_full()
                    .rounded(px(2.))
                    // The buffered part lies over the track, and a sound here is read whole.
                    .bg(inks.ink.opacity(match slider {
                        Slider::Time => 0.632,
                        Slider::Volume => 0.2,
                    }))
                    .child(
                        canvas(move |bounds, _, _| place.set(bounds), |_, (), _, _| {})
                            .absolute()
                            .size_full(),
                    )
                    .child(
                        div()
                            .absolute()
                            .h(px(4.))
                            .w(gpui_kit::relative(share))
                            .rounded_full()
                            .bg(ink),
                    )
                    .child(thumb),
            )
    }

    fn button(&self, at: usize, glyph: &'static str, inks: &Inks) -> Stateful<Div> {
        let hover = inks.hover;
        self.plain_button(at, glyph, inks)
            .hover(move |style| style.bg(hover))
    }

    fn plain_button(&self, at: usize, glyph: &'static str, inks: &Inks) -> Stateful<Div> {
        let ring = inks.ink.opacity(0.87);
        div()
            .id(("audio-button", at))
            .track_focus(&self.focus[at])
            .tab_index(0)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(32.))
            .rounded_full()
            .cursor_pointer()
            .focus_visible(move |style| style.shadow(vec![css_shadow(ring, 0., 0., 1.)]))
            .child(icon(glyph, px(20.), inks.ink))
    }

    fn volume(&self, inks: &Inks, cx: &Context<Self>) -> AnyElement {
        let volume = self.player.read(cx).volume();
        let open = self.volume_open == Some(true);
        let glyph = if volume > 0. {
            "media-volume"
        } else {
            "media-muted"
        };
        let mute = self
            .plain_button(3, glyph, inks)
            .on_click(cx.listener(|this, _, _, cx| {
                this.player.update(cx, Player::toggle_muted);
            }));
        let slider = self.slider(Slider::Volume, volume, inks, cx);
        let held = self.held == Some(Slider::Volume);
        let shade = inks.hover;
        let room = div()
            .id("audio-volume-room")
            .flex()
            .flex_none()
            .items_center()
            .justify_end()
            .h(px(32.))
            .rounded_full()
            .overflow_hidden()
            .when(open, |room| room.bg(shade))
            .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                if !held && this.volume_open.unwrap_or_default() != *over {
                    this.volume_open = Some(*over);
                    cx.notify();
                }
            }))
            .when(open, |room| {
                room.child(div().flex().flex_none().w(px(52.)).child(slider))
            })
            .child(mute);
        let width = move |share: f32| px(32. + 68. * share);
        let still = self.volume_open.is_none() || cx.reduce_motion();
        if still {
            return room.w(width(f32::from(u8::from(open)))).into_any_element();
        }
        let ease = crate::toast::cubic_bezier(0.25, 0.1, 0.25, 1.);
        room.with_animation(
            ("audio-volume-width", usize::from(open)),
            Animation::new(VOLUME_TIME).with_easing(ease),
            move |room, share| room.w(width(if open { share } else { 1. - share })),
        )
        .into_any_element()
    }

    fn menu(&self, menu: Menu, inks: &Inks, cx: &Context<Self>) -> impl IntoElement + use<> {
        let ink = inks.ink.opacity(0.87);
        let held = inks.held;
        let row = |id: usize| {
            div()
                .id(("audio-menu", id))
                .tab_index(0)
                .flex()
                .items_center()
                .h(px(48.))
                .px(px(16.))
                .cursor_pointer()
                .hover(move |style| style.bg(held))
                .focus(move |style| style.bg(held))
        };
        let wide = |glyph, text: &'static str| {
            [
                div()
                    .ml(px(-9.))
                    .mr(px(6.))
                    .size(px(32.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .child(icon(glyph, px(20.), inks.ink)),
                div().child(text),
            ]
        };
        let rows: Vec<AnyElement> = match menu {
            Menu::Main => {
                let save = self.save.clone().map(|save| {
                    row(0)
                        .children(wide("media-download", "Download"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.menu = None;
                            save(cx);
                            cx.notify();
                        }))
                        .into_any_element()
                });
                let speed = row(1)
                    .children(wide("media-speed", "Playback speed"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.menu = Some(Menu::Speed);
                        cx.notify();
                    }));
                save.into_iter().chain([speed.into_any_element()]).collect()
            }
            Menu::Speed => {
                let now = self.player.read(cx).speed();
                let back = row(0)
                    .px(px(20.))
                    .gap(px(20.))
                    .child(icon("media-back", px(18.), inks.ink))
                    .child("Options")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.menu = Some(Menu::Main);
                        cx.notify();
                    }));
                let speeds = SPEEDS.iter().enumerate().map(|(at, speed)| {
                    #[allow(clippy::float_cmp)]
                    let (plain, chosen) = (*speed == 1., *speed == now);
                    let name = if plain {
                        "Normal".to_owned()
                    } else {
                        speed.to_string()
                    };
                    row(at + 1)
                        .pl(px(58.))
                        .justify_between()
                        .child(name)
                        .when(chosen, |row| {
                            row.child(icon("media-check", px(18.), rgb(0x42_85f4).into()))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.menu = None;
                            this.player
                                .update(cx, |player, cx| player.set_speed(*speed, cx));
                            cx.notify();
                        }))
                        .into_any_element()
                });
                std::iter::once(back.into_any_element())
                    .chain(speeds)
                    .collect()
            }
        };
        deferred(
            div()
                .id("audio-menu-list")
                .occlude()
                .absolute()
                .right(px(4.))
                .bottom(px(4.))
                .w(px(200.))
                .max_h(px(250.))
                .overflow_y_scroll()
                .rounded(px(2.))
                .bg(inks.menu)
                .shadow(vec![css_shadow(gpui_kit::black().opacity(0.4), 1., 9., 0.)])
                .text_size(px(12.))
                .text_color(ink)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" => {
                            this.menu = None;
                            window.focus(&this.focus[0], cx);
                            cx.notify();
                        }
                        "down" => window.focus_next(cx),
                        "up" => window.focus_prev(cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.menu = None;
                    cx.notify();
                }))
                .children(rows),
        )
        .with_priority(1)
    }
}

impl Render for AudioView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let inks = Inks::new(theme(cx).is_dark());
        let player = self.player.read(cx);
        let (at, whole) = (player.position(), player.duration());
        let share = if whole > 0. { at / whole } else { 0. };
        let glyph = if player.is_playing() {
            "media-pause"
        } else {
            "media-play"
        };
        let play = self
            .button(0, glyph, &inks)
            .on_click(cx.listener(|this, _, _, cx| this.player.update(cx, Player::toggle)));
        let more = div()
            .relative()
            .flex_none()
            .child(self.button(MORE, "media-more", &inks).on_click(cx.listener(
                |this, _, _, cx| {
                    this.menu = Some(Menu::Main);
                    cx.notify();
                },
            )))
            .children(self.menu.map(|menu| self.menu(menu, &inks, cx)));
        let time = div()
            .flex()
            .flex_none()
            .whitespace_nowrap()
            .text_color(inks.ink.opacity(0.87))
            .child(div().ml(px(5.)).child(clock(at, whole)))
            .child(div().ml(px(3.)).child("/"))
            .child(div().ml(px(3.)).child(clock(whole, whole)));
        let timeline = self.slider(Slider::Time, share as f32, &inks, cx);
        let holds = self.held.is_some();
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .p_6()
            .font_family(self.font.clone())
            .text_size(px(14.))
            .line_height(px(17.))
            .when(holds, |area| {
                area.on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                    if let Some(slider) = this.held {
                        this.slide(slider, event.position.x, cx);
                    }
                }))
                .on_mouse_up(MouseButton::Left, cx.listener(Self::release))
                .on_mouse_up_out(MouseButton::Left, cx.listener(Self::release))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .w_full()
                    .max_w(dp(576.))
                    .h(px(54.))
                    .px(px(10.))
                    .rounded_full()
                    .bg(inks.surface)
                    .child(play)
                    .child(time)
                    .child(div().flex().flex_1().px(px(16.)).child(timeline))
                    .child(self.volume(&inks, cx))
                    .child(more),
            )
    }
}

impl AudioView {
    fn release(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.held = None;
        cx.notify();
    }
}

enum Loaded {
    Not {
        _loading: Task<()>,
    },
    Ready(
        Entity<Player>,
        #[expect(dead_code, reason = "keeps the subscriptions")] [Subscription; 2],
    ),
    Failed,
}

/// What a chip does with a press on its name.
pub type Open = Rc<dyn Fn(&mut Window, &mut App)>;

/// Where a chip stands.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// A message that is nothing but its sounds: the chip is the bubble.
    Bubble,
    Message,
    Text,
}

/// `InlineAudioPreview`: a sound in a message, which loads when it comes into view and stops
/// when it leaves.
#[derive(IntoElement)]
pub struct AudioSlot {
    pub id: SharedString,
    pub name: String,
    pub place: Place,
    pub read: Reader,
    pub open: Option<Open>,
}

impl RenderOnce for AudioSlot {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            name,
            place,
            read,
            open,
        } = self;
        window.use_keyed_state(id, cx, |_, cx| AudioChip::new(name, place, &read, open, cx))
    }
}

/// `AudioChip`.
struct AudioChip {
    name: String,
    place: Place,
    open: Option<Open>,
    loaded: Loaded,
}

impl AudioChip {
    fn new(
        name: String,
        place: Place,
        read: &Reader,
        open: Option<Open>,
        cx: &mut Context<Self>,
    ) -> Self {
        let bytes = read(super::REMOTE_LIMIT, cx);
        let file = name.clone();
        let loading = cx.spawn(async move |this, cx| {
            let sound = match bytes.await {
                Ok(bytes) => Sound::open(file, bytes).await,
                Err(ReadError::TooLarge(_) | ReadError::Unavailable) => None,
            };
            let _ = this.update(cx, |this, cx| {
                this.loaded = match sound {
                    Some((sound, worker)) => {
                        let player = cx.new(|_| {
                            let mut player = Player::new(sound, worker);
                            player.rest();
                            player
                        });
                        let watch = [
                            cx.observe(&player, |_, _, cx| cx.notify()),
                            cx.subscribe(&player, |this, _, _: &Failed, cx| {
                                this.loaded = Loaded::Failed;
                                cx.notify();
                            }),
                        ];
                        Loaded::Ready(player, watch)
                    }
                    None => Loaded::Failed,
                };
                cx.notify();
            });
        });
        Self {
            name,
            place,
            open,
            loaded: Loaded::Not { _loading: loading },
        }
    }
}

impl Render for AudioChip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let name = self.name.as_str();
        let failed = matches!(self.loaded, Loaded::Failed);
        let bubble = self.place == Place::Bubble;
        let accent = if failed {
            theme.destructive
        } else {
            crate::chips::file_ink(&theme)
        };
        let ink = if self.place == Place::Text {
            accent
        } else {
            theme.foreground
        };
        let clock = |seconds: f64| clock(seconds, 0.);
        let (glyph, share, time) = match &self.loaded {
            Loaded::Failed => ("triangle-alert", 0., t("Unavailable").to_owned()),
            Loaded::Not { .. } => ("loader-circle", 0., "...".to_owned()),
            Loaded::Ready(player, _) => {
                let player = player.read(cx);
                let (at, whole) = (player.position(), player.duration());
                let time = if at > 0. || player.is_playing() {
                    format!("{} / {}", clock(at), clock(whole))
                } else {
                    clock(whole)
                };
                let share = if whole > 0. { at / whole } else { 0. };
                let glyph = if player.is_playing() { "pause" } else { "play" };
                (glyph, share, time)
            }
        };
        let shade = accent.opacity(0.17);
        let act = div()
            .id("audio-chip-play")
            .tab_index(0)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(14.))
            .rounded(dp(4.))
            .hover(move |style| style.bg(shade))
            .focus_visible({
                let ring = css_shadow(theme.ring, 0., 0., 1.);
                move |style| style.shadow(vec![ring])
            })
            .when(!matches!(self.loaded, Loaded::Not { .. }), |act| {
                act.cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        match &this.loaded {
                            Loaded::Ready(player, _) => player.update(cx, Player::toggle),
                            Loaded::Failed => {
                                if let Some(open) = &this.open {
                                    open(window, cx);
                                }
                            }
                            Loaded::Not { .. } => {}
                        }
                    }))
            })
            .child(icon(glyph, dp(14.), ink));
        let shown = crate::chips::short_name(name);
        let title = div()
            .id("audio-chip-name")
            .min_w_0()
            .truncate()
            .when(bubble, Styled::flex_1)
            .when(!bubble, |title| title.max_w(dp(288.)))
            .child(shown)
            .when_some(self.open.clone(), |title, open| {
                title
                    .tab_index(0)
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        open(window, cx);
                    })
            });
        let tip = if failed {
            t("Audio unavailable. Open the file or retry playback.").to_owned()
        } else {
            name.to_owned()
        };
        div()
            .id("audio-chip")
            .relative()
            .flex()
            .items_center()
            .max_w_full()
            .overflow_hidden()
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(ink)
            .rounded(dp(4.))
            .gap(dp(2.8))
            .when(bubble, |chip| {
                chip.w(dp(256.))
                    .gap_2()
                    .rounded(dp(16.))
                    .bg(theme.message_surface)
                    .px_3()
                    .py_2()
                    .text_sm()
            })
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(gpui_kit::relative(share as f32))
                    .bg(shade),
            )
            .child(act)
            .child(title)
            .child(div().flex_none().text_size(dp(10.)).child(time))
            .tip(tip)
    }
}
