//! The Files surface's look: the tree (`@pierre/trees` with `PIERRE_TREE_UNSAFE_CSS`), the file
//! subheader (`FILE_SURFACE_SUBHEADER_CLASS`) with breadcrumbs and `FileSurfaceAction`s, the
//! code view (Pierre's editor: line numbers, the caret line, the syntax palette) and the image
//! preview (`PreviewImageContent`).

use std::sync::Arc;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::Input;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, DispatchPhase, FontWeight, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit,
    ParentElement, Render, ScrollEvent, SharedString, StatefulInteractiveElement, Styled,
    StyledImage, StyledText, TextRun, WeakEntity, Window, deferred, div, img, list, px, rgb,
    uniform_list,
};

use super::model::{Row, breadcrumbs, name_of};
use super::{FileState, FilesPanel, Picture, Text};
use crate::assets::MONO_FONT;
use crate::theme::Theme;
use crate::ui::{icon, popup, theme, tip};

/// Pierre's compact rows: 24px, 0.4rem padding, 16px icons, `--trees-level-gap`.
const ROW_HEIGHT: f32 = 24.;
const ROW_PAD: f32 = 6.4;
const LEVEL: f32 = 18.7;
const ICON_GAP: f32 = 4.4;
/// Pierre's editor: 13px code on 20px lines, `1ch` of the code font.
pub const LINE_HEIGHT: f32 = 20.;
pub const CODE_SIZE: f32 = 13.;
const CH: f32 = 7.8;

/// `EDITORS` labels (`packages/contracts/src/editor.ts`); the file manager is "Files" on Linux.
pub(crate) fn editor_label(id: &str) -> &'static str {
    match id {
        "cursor" => "Cursor",
        "trae" => "Trae",
        "kiro" => "Kiro",
        "vscode" => "VS Code",
        "vscode-insiders" => "VS Code Insiders",
        "vscodium" => "VSCodium",
        "zed" => "Zed",
        "antigravity" => "Antigravity",
        "idea" => "IntelliJ IDEA",
        "aqua" => "Aqua",
        "clion" => "CLion",
        "datagrip" => "DataGrip",
        "dataspell" => "DataSpell",
        "goland" => "GoLand",
        "phpstorm" => "PhpStorm",
        "pycharm" => "PyCharm",
        "rider" => "Rider",
        "rubymine" => "RubyMine",
        "rustrover" => "RustRover",
        "webstorm" => "WebStorm",
        "file-manager" => "Files",
        "devin" => "Devin",
        _ => "Editor",
    }
}

/// The code view's colours: `--code-background` and Pierre's line numbers and caret line.
struct CodeColors {
    bg: Hsla,
    number: Hsla,
    active_bg: Hsla,
    active_number_bg: Hsla,
    active_number: Hsla,
}

/// Pierre's line numbers: the caret line's sits on a band that stops 2px short of the text's.
#[derive(Clone, Copy)]
pub struct CodeGutter {
    pub width: f32,
    number: Hsla,
    active: Hsla,
    band: Hsla,
}

impl CodeGutter {
    pub fn new(theme: &Theme, lines: usize) -> Self {
        let digits = lines.max(1).to_string().len() as f32;
        let colors = CodeColors::of(theme);
        Self {
            width: 25.4 + CH * digits,
            number: colors.number,
            active: colors.active_number,
            band: colors.active_number_bg,
        }
    }

    /// Where the code starts, from the gutter's left edge.
    pub fn text_start(self) -> f32 {
        self.width + CH
    }

    /// Paints the number of `line` (0-based) in the gutter's `bounds`, its row starting at `y`.
    pub fn paint_number(
        self,
        line: usize,
        active: bool,
        bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
        y: gpui_kit::Pixels,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) {
        if active {
            window.paint_quad(gpui_kit::fill(
                gpui_kit::Bounds::new(
                    gpui_kit::point(bounds.left(), y),
                    gpui_kit::size(bounds.size.width - px(2.), px(LINE_HEIGHT)),
                ),
                self.band,
            ));
        }
        let text = SharedString::from((line + 1).to_string());
        let run = TextRun {
            len: text.len(),
            font: gpui_kit::font(MONO_FONT),
            color: if active { self.active } else { self.number },
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window
            .text_system()
            .shape_line(text, px(CODE_SIZE), &[run], None);
        let x = bounds.right() - px(CH) - shaped.width;
        let _ = shaped.paint(
            gpui_kit::point(x, y),
            px(LINE_HEIGHT),
            gpui_kit::TextAlign::Left,
            None,
            window,
            cx,
        );
    }
}

impl CodeColors {
    fn of(theme: &Theme) -> Self {
        if theme.is_dark() {
            Self {
                bg: rgb(0x10_10_10).into(),
                number: rgb(0x9b_9b_9b).into(),
                active_bg: rgb(0x1a_23_2e).into(),
                active_number_bg: rgb(0x1a_23_2e).into(),
                active_number: rgb(0x53_af_ff).into(),
            }
        } else {
            Self {
                bg: rgb(0xff_ff_ff).into(),
                number: rgb(0x56_56_56).into(),
                active_bg: rgb(0xe6_f0_ff).into(),
                active_number_bg: rgb(0xe6_f0_ff).into(),
                active_number: rgb(0x20_64_9e).into(),
            }
        }
    }
}

/// A `FileSurfaceAction`: a 28px ghost button (`icon-sm`) or toggle, its glyph 14px.
pub(crate) fn action(
    id: &'static str,
    glyph: &'static str,
    label: &'static str,
    pressed: Option<bool>,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    let on = pressed == Some(true);
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(28.))
        .rounded(px(8.))
        .cursor_pointer()
        .when(on, |button| button.bg(theme.foreground.opacity(0.04)))
        .hover(move |style| style.bg(hover))
        .child(icon(
            glyph,
            px(14.),
            if pressed.is_some() {
                theme.foreground.opacity(0.8)
            } else {
                theme.muted_foreground
            },
        ))
        .tooltip(tip(label))
}

/// A 24px icon button of the tree's subheader (`size="icon-xs"`).
fn small_button(
    id: &'static str,
    glyph: &'static str,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(24.))
        .rounded(px(8.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(icon(glyph, px(14.), theme.muted_foreground))
        .tooltip(tip(label))
}

/// `ReadOnlySourcePreview`: a file's lines with their numbers and colours, long ones wrapped.
pub(crate) fn source_preview(
    text: Arc<Text>,
    state: gpui_kit::ListState,
    theme: &Theme,
) -> AnyElement {
    let colors = CodeColors::of(theme);
    let number_w = CodeGutter::new(theme, text.lines.len()).width;
    let palette = crate::highlight::palette();
    let last = text.lines.len().saturating_sub(1);
    div()
        .flex_1()
        .min_h_0()
        .bg(colors.bg)
        .font_family(MONO_FONT)
        .text_size(px(CODE_SIZE))
        .line_height(px(LINE_HEIGHT))
        .child(
            list(state, move |index, _, _| {
                let line = text.lines.get(index).map(String::as_str).unwrap_or("");
                let names = text.names.get(index).map_or(&[][..], Vec::as_slice);
                div()
                    .flex()
                    .w_full()
                    .min_h(px(LINE_HEIGHT))
                    .when(index == 0, Styled::pt_2)
                    .when(index == last, Styled::pb_2)
                    .child(
                        div()
                            .flex_none()
                            .w(px(number_w))
                            .pr(px(CH))
                            .text_right()
                            .text_color(colors.number)
                            .child((index + 1).to_string()),
                    )
                    .child(div().flex_1().min_w_0().px(px(CH)).child(
                        crate::diff::view::highlighted(
                            line,
                            names,
                            &[],
                            colors.bg,
                            palette.as_ref(),
                        ),
                    ))
                    .into_any_element()
            })
            .size_full(),
        )
        .into_any_element()
}

impl FilesPanel {
    /// `FileBrowserPanel`: the refresh / search / expand-all row, the states, the tree.
    fn browser(&mut self, inset: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx).clone();
        let rows = Arc::new(self.rows());
        let searching = self.searching();
        let no_matches = self.no_matches();
        let truncated = searching
            && !self.search_pending
            && self
                .search_result
                .as_ref()
                .is_some_and(|(_, _, truncated)| *truncated);
        let ready = self.listings.is_listed("");
        let has_folders = self
            .listings
            .children
            .get("")
            .is_some_and(|entries| entries.iter().any(|e| e.dir));
        let collapses = self.all_expanded();
        let focused = self.focus.contains_focused(window, cx);
        let search_focused =
            gpui_kit::Focusable::focus_handle(self.search.read(cx), cx).is_focused(window);
        let subheader = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(px(36.))
            .mb_1()
            .px_2()
            .child(
                small_button(
                    "files-refresh",
                    "refresh-cw",
                    if self.loading.is_empty() {
                        "Refresh files"
                    } else {
                        "Refreshing…"
                    },
                    &theme,
                )
                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                div()
                    .id("files-search")
                    .relative()
                    .flex()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .h(px(28.))
                    .rounded(px(8.))
                    .border_1()
                    .text_sm()
                    // `InputGroup variant="ghost"`: no chrome until hovered or focused, then the
                    // ring border with its 3px inset ring at 24%.
                    .map(|field| {
                        if search_focused {
                            field.border_color(theme.ring).bg(theme.background).child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .rounded(px(7.))
                                    .border(px(3.))
                                    .border_color(theme.ring.opacity(0.24)),
                            )
                        } else {
                            let hover = theme.muted.opacity(0.4);
                            field
                                .border_color(gpui_kit::transparent_black())
                                .hover(move |style| style.bg(hover))
                        }
                    })
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" {
                            if this.query.is_empty() {
                                window.focus(&this.focus, cx);
                            } else {
                                this.clear_search(window, cx);
                            }
                            cx.stop_propagation();
                        } else if event.keystroke.key == "down" {
                            window.focus(&this.focus, cx);
                            this.tree_key("down", cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        Input::new(&self.search)
                            .appearance(false)
                            .small()
                            .px(px(9.)),
                    ),
            )
            .when(has_folders, |header| {
                header.child(
                    small_button(
                        "files-toggle-all",
                        if collapses {
                            "chevrons-down-up"
                        } else {
                            "chevrons-up-down"
                        },
                        if collapses {
                            "Collapse all folders"
                        } else {
                            "Expand all folders"
                        },
                        &theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_all(cx))),
                )
            });
        let status = |text: String, color: Hsla| {
            div()
                .px_3()
                .py_1()
                .text_xs()
                .line_height(px(16.))
                .text_color(color)
                .child(text)
        };
        let mut body = div().flex().flex_col().flex_1().min_h_0();
        if let Some(error) = &self.list_error {
            body = body.child(
                div()
                    .id("files-error")
                    .p_4()
                    .text_xs()
                    .line_height(px(19.5))
                    .text_color(theme.destructive)
                    .cursor_pointer()
                    .child(format!("{error} Click to retry."))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );
        }
        if truncated {
            body = body.child(status(
                "More matches available. Refine your search.".into(),
                theme.muted_foreground,
            ));
        }
        if (!ready || (searching && self.search_pending)) && (rows.is_empty() || no_matches) {
            body = body.child(status("Loading files…".into(), theme.muted_foreground));
        }
        if no_matches {
            body = body.when(ready && !self.search_pending, |body| {
                body.child(
                    div()
                        .px_3()
                        .py_4()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("No matching files."),
                )
            });
        } else {
            // A search shows its first match focused while typing goes on (`focusCandidate`).
            let ring = focused || (searching && search_focused);
            body = body.child(self.tree(rows, ring, &theme, cx));
        }
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .when(inset, Styled::pt_0)
            .child(subheader)
            .child(body)
            .into_any_element()
    }

    fn tree(
        &self,
        rows: Arc<Vec<Row>>,
        focused: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let panel = cx.entity().downgrade();
        let selected = self.selected.clone();
        let cursor = self.cursor.clone();
        let loading = self.loading.clone();
        let menu_row = self.row_menu.as_ref().map(|(_, row)| row.path.clone());
        // Pierre draws the focused row's parent guide solid under that folder's whole subtree
        // (`data-ancestor-path`) and every other guide only while the tree is hovered.
        let hovered = self.tree_hovered;
        let solid = cursor.as_ref().and_then(|path| {
            let at = rows.iter().position(|row| &row.path == path)?;
            let depth = rows[at].depth;
            let parent = rows[..at].iter().rposition(|row| row.depth < depth)?;
            let end = rows[parent + 1..]
                .iter()
                .position(|row| row.depth <= rows[parent].depth)
                .map_or(rows.len(), |n| parent + 1 + n);
            Some((parent + 1..end, rows[parent].depth + 1))
        });
        let scroll_theme = theme.clone();
        let theme = theme.clone();
        let count = rows.len();
        let handle = self.tree_scroll.clone();
        let base = handle.0.borrow().base_handle.clone();
        div()
            .id("files-tree")
            .group("files-tree")
            .relative()
            .flex_1()
            .min_h_0()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.tree_hovered = *hovered;
                cx.notify();
            }))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let keys = &event.keystroke;
                if keys.modifiers.control && keys.key == "f" {
                    this.search.update(cx, |input, cx| input.focus(window, cx));
                    cx.stop_propagation();
                    return;
                }
                if keys.modifiers.control || keys.modifiers.alt || keys.modifiers.platform {
                    return;
                }
                if this.row_menu_key(keys.key.as_str(), window, cx)
                    || this.tree_key(keys.key.as_str(), cx)
                {
                    cx.stop_propagation();
                }
            }))
            .child(
                uniform_list("files-rows", count, move |range, _, _| {
                    range
                        .map(|index| {
                            let row = &rows[index];
                            row_element(
                                index,
                                row,
                                RowState {
                                    selected: selected.as_deref() == Some(row.path.as_str()),
                                    focused: focused
                                        && menu_row.is_none()
                                        && cursor.as_deref() == Some(row.path.as_str()),
                                    menu: menu_row.as_deref() == Some(row.path.as_str()),
                                    loading: row.dir && row.expanded && loading.contains(&row.path),
                                    hovered,
                                    solid: solid
                                        .as_ref()
                                        .filter(|(range, _)| range.contains(&index))
                                        .map(|(_, level)| *level),
                                },
                                &theme,
                                panel.clone(),
                            )
                        })
                        .collect()
                })
                .px_4()
                .size_full()
                .track_scroll(&handle),
            )
            .child(crate::ui::scrollbar(&base, "files-tree", &scroll_theme))
            .into_any_element()
    }

    /// The file subheader (`FILE_SURFACE_SUBHEADER_CLASS` in the inline panel: 28px, 12px below).
    fn subheader(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let (_, project) = self.workspace(cx).unwrap_or_default();
        let path = self.target.path.clone().unwrap_or_default();
        let trail = self.target.trail.clone().unwrap_or_else(|| path.clone());
        let crumbs = breadcrumbs(&project, &trail);
        let current = crumbs
            .iter()
            .position(|(_, crumb)| *crumb == path)
            .unwrap_or(crumbs.len() - 1);
        let last = crumbs.len() - 1;
        let hover = theme.accent;
        let fg = theme.foreground;
        let crumb_elements: Vec<AnyElement> = crumbs
            .into_iter()
            .enumerate()
            .map(|(index, (label, crumb))| {
                let item = div().flex().flex_none().items_center().min_w_0();
                let label_el: AnyElement = if index == current {
                    div()
                        .max_w(px(160.))
                        .truncate()
                        .px(px(2.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(label)
                        .into_any_element()
                } else {
                    let target = crumb.clone();
                    div()
                        .id(SharedString::from(format!("crumb-{crumb}")))
                        .max_w(px(160.))
                        .truncate()
                        .px(px(2.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_color(if index > current {
                            theme.muted_foreground.opacity(0.7)
                        } else {
                            theme.muted_foreground
                        })
                        .hover(move |style| style.bg(hover).text_color(fg))
                        .tooltip(tip(if crumb.is_empty() {
                            project.clone()
                        } else {
                            crumb.clone()
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| this.navigate(&target, cx)))
                        .child(label)
                        .into_any_element()
                };
                let chevron = (index != last).then(|| {
                    let open = self
                        .crumb_menu
                        .as_ref()
                        .is_some_and(|menu| menu.crumb == crumb);
                    let target = crumb.clone();
                    div()
                        .relative()
                        .child(
                            div()
                                .id(SharedString::from(format!("crumb-menu-{crumb}")))
                                .flex()
                                .items_center()
                                .justify_center()
                                .mx(px(2.))
                                .w(px(16.))
                                .h(px(20.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .when(open, |button| button.bg(hover))
                                .hover(move |style| style.bg(hover))
                                .child(icon(
                                    "chevron-right",
                                    px(14.),
                                    if open {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground.opacity(0.6)
                                    },
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_crumb_menu(&target, cx);
                                })),
                        )
                        .when(open, |anchor| {
                            anchor.child(
                                deferred(
                                    div()
                                        .absolute()
                                        .top(px(24.))
                                        .left(px(2.))
                                        .child(self.crumb_menu_popup(theme, cx)),
                                )
                                .with_priority(1),
                            )
                        })
                });
                item.child(label_el).children(chevron).into_any_element()
            })
            .collect();
        let file = self.file.as_ref();
        let text = match file.map(|file| &file.state) {
            Some(FileState::Text(text)) => Some(text.clone()),
            _ => None,
        };
        let is_folder =
            matches!(file.map(|f| &f.state), Some(FileState::Folder)) || self.target.path.is_none();
        let previewing = !is_folder;
        let wrap = self.word_wrap(cx);
        let markdown = name_of(&path).to_ascii_lowercase().ends_with(".md");
        // `showsRawText`: word wrap only applies to the source view.
        let raw = text.is_some() && !(markdown && render_markdown(cx));
        let copyable = text
            .as_ref()
            .is_some_and(|text| !text.contents.is_empty() && !text.truncated);
        let savable = previewing;
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(px(28.))
            .mb_3()
            .px_3()
            .bg(theme.background)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .items_center()
                    .text_xs()
                    .children(crumb_elements),
            )
            .child(self.open_in(&path, is_folder, theme, cx))
            .when(raw, |row| {
                row.child(
                    action(
                        "files-wrap",
                        "wrap-text",
                        if wrap {
                            "Disable word wrap"
                        } else {
                            "Enable word wrap"
                        },
                        Some(wrap),
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.wrap_override = Some(!wrap);
                        cx.notify();
                    })),
                )
            })
            .when(markdown && text.is_some(), |row| {
                let rendered = render_markdown(cx);
                row.child(
                    action(
                        "files-render",
                        if rendered { "code-xml" } else { "eye" },
                        if rendered {
                            "Show markdown source"
                        } else {
                            "Show rendered markdown"
                        },
                        Some(rendered),
                        theme,
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        crate::settings::store::set_client(
                            vec![("renderMarkdown".into(), serde_json::Value::from(!rendered))],
                            cx,
                        );
                        cx.notify();
                    })),
                )
            })
            .when(copyable, |row| {
                row.child(
                    action(
                        "files-copy",
                        if self.copied { "check" } else { "copy" },
                        if self.copied {
                            "Copied"
                        } else {
                            "Copy contents"
                        },
                        None,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.copy_contents(cx))),
                )
            })
            .when(savable, |row| {
                row.child(
                    action("files-save", "download", "Save file", None, theme)
                        .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                )
            })
            .when(previewing, |row| {
                row.child(
                    action(
                        "files-explorer",
                        "folder-tree",
                        if self.explorer_open {
                            "Hide file explorer"
                        } else {
                            "Show file explorer"
                        },
                        Some(self.explorer_open),
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_explorer(cx))),
                )
            })
            .into_any_element()
    }

    /// `OpenInPicker compact`: the preferred editor, and the menu that picks it.
    fn open_in(
        &mut self,
        path: &str,
        folder: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let session = self.session.read(cx);
        let available: Vec<String> = session.server_config["availableEditors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e.as_str().map(str::to_owned))
            .collect();
        let stored = crate::settings::store::client_value("lastEditor", cx);
        let preferred = stored
            .as_str()
            .filter(|e| available.iter().any(|a| a == e))
            .map(str::to_owned)
            .or_else(|| available.first().cloned());
        let border = theme.input;
        let bg = if theme.is_dark() {
            theme.foreground.opacity(0.035)
        } else {
            theme.background
        };
        let hover = theme.accent;
        let glyph = match preferred.as_deref() {
            Some("file-manager") => "folder-closed",
            _ => "square-arrow-out-up-right",
        };
        let target = path.to_owned();
        let menu_open = self.editor_menu;
        let chord = crate::keybindings::shortcut("editor.openFavorite", "mod+o", cx)
            .map(|spec| crate::keybindings::label(&spec));
        let _ = folder;
        div()
            .relative()
            .flex()
            .flex_none()
            .child(
                div()
                    .id("files-open-in")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(25.))
                    .h(px(24.))
                    .border_1()
                    .border_r_0()
                    .border_color(border)
                    .rounded_l(px(8.))
                    .bg(bg)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .child(icon(glyph, px(14.), theme.muted_foreground))
                    .tooltip(tip("Open file in preferred editor"))
                    .on_click(cx.listener(move |this, _, _, cx| this.open_in_editor(&target, cx))),
            )
            .child(div().w(px(1.)).h(px(24.)).bg(border))
            .child(
                div()
                    .id("files-choose-editor")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(24.))
                    .h(px(24.))
                    .border_1()
                    .border_l_0()
                    .border_color(border)
                    .rounded_r(px(8.))
                    .bg(bg)
                    .cursor_pointer()
                    .when(menu_open, |button| button.bg(hover))
                    .hover(move |style| style.bg(hover))
                    .child(icon("chevron-down", px(16.), theme.muted_foreground))
                    .when(!menu_open, |button| button.tooltip(tip("Choose editor")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.editor_menu = !this.editor_menu;
                        if this.editor_menu {
                            this.editor_focus.focus(window, cx);
                        }
                        cx.notify();
                    })),
            )
            .when(menu_open, |anchor| {
                let rows = if available.is_empty() {
                    vec![
                        div()
                            .px_2()
                            .h(px(32.))
                            .flex()
                            .items_center()
                            .text_sm()
                            .opacity(0.64)
                            .child("No installed editors found")
                            .into_any_element(),
                    ]
                } else {
                    available
                        .iter()
                        .enumerate()
                        .map(|(index, editor)| {
                            let editor = editor.clone();
                            let glyph = if editor == "file-manager" {
                                "folder-closed"
                            } else {
                                "square-arrow-out-up-right"
                            };
                            // `MenuItem`: `sm:min-h-7`, and its icon's `-mx-0.5` at 80%.
                            div()
                                .id(("editor", index))
                                .flex()
                                .items_center()
                                .gap_2()
                                .h(px(28.))
                                .px_2()
                                .rounded(px(4.))
                                .text_sm()
                                .text_color(theme.foreground)
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover))
                                .child(div().mx(px(-2.)).child(icon(
                                    glyph,
                                    px(16.),
                                    theme.muted_foreground.opacity(0.8),
                                )))
                                .child(editor_label(&editor))
                                .when_some(
                                    chord
                                        .clone()
                                        .filter(|_| preferred.as_deref() == Some(editor.as_str())),
                                    |row, chord| {
                                        row.child(
                                            div()
                                                .ml_auto()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.muted_foreground)
                                                .child(chord),
                                        )
                                    },
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    crate::settings::store::set_client(
                                        vec![(
                                            "lastEditor".into(),
                                            serde_json::Value::from(editor.clone()),
                                        )],
                                        cx,
                                    );
                                    this.editor_menu = false;
                                    cx.notify();
                                }))
                                .into_any_element()
                        })
                        .collect()
                };
                anchor.child(
                    deferred(
                        div().absolute().top(px(28.)).right_0().child(
                            popup(theme)
                                .id("files-editor-menu")
                                .track_focus(&self.editor_focus)
                                .on_key_down(cx.listener(
                                    |this, event: &KeyDownEvent, window, cx| {
                                        if event.keystroke.key == "escape" {
                                            this.editor_menu = false;
                                            this.code_focus.focus(window, cx);
                                            cx.stop_propagation();
                                            cx.notify();
                                        }
                                    },
                                ))
                                .min_w(px(160.))
                                .p_1()
                                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                    this.editor_menu = false;
                                    cx.notify();
                                }))
                                .children(rows),
                        ),
                    )
                    .with_priority(1),
                )
            })
            .into_any_element()
    }

    /// `BreadcrumbMenuContent`: Back, then the folder's entries (folders first).
    fn crumb_menu_popup(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(menu) = &self.crumb_menu else {
            return div().into_any_element();
        };
        let (_, project) = self.workspace(cx).unwrap_or_default();
        let hover = theme.accent;
        let current = self.target.path.clone().unwrap_or_default();
        let parent = self.crumb_parent();
        let highlight = menu.highlight;
        let item = |id: SharedString| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap_2()
                .h(px(28.))
                .px_2()
                .rounded(px(4.))
                .text_sm()
                .text_color(theme.foreground)
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        if let Some(parent) = parent {
            let label = if parent.is_empty() {
                project.clone()
            } else {
                name_of(&parent).to_owned()
            };
            rows.push(
                item("crumb-back".into())
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .child(icon("arrow-left", px(16.), theme.muted_foreground))
                    .child(div().truncate().child(format!("Back to {label}")))
                    .on_click(cx.listener(move |this, _, _, cx| this.crumb_menu_dir(&parent, cx)))
                    .into_any_element(),
            );
            rows.push(
                div()
                    .mx_2()
                    .my_1()
                    .h(px(1.))
                    .bg(theme.border)
                    .into_any_element(),
            );
        }
        match &menu.entries {
            None => rows.push(
                item("crumb-loading".into())
                    .opacity(0.64)
                    .child(icon("loader-circle", px(16.), theme.muted_foreground))
                    .child("Loading folder…")
                    .into_any_element(),
            ),
            Some(Err(_)) => {
                let dir = menu.dir.clone();
                rows.push(
                    item("crumb-retry".into())
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .child(icon("refresh-cw", px(16.), theme.muted_foreground))
                        .child("Retry loading folder")
                        .on_click(cx.listener(move |this, _, _, cx| this.crumb_menu_dir(&dir, cx)))
                        .into_any_element(),
                );
            }
            Some(Ok(entries)) if entries.is_empty() => rows.push(
                item("crumb-empty".into())
                    .opacity(0.64)
                    .child("This folder is empty.")
                    .into_any_element(),
            ),
            Some(Ok(entries)) => {
                for (index, entry) in entries.iter().enumerate() {
                    let path = entry.path.clone();
                    let dir = entry.dir;
                    let is_current = !dir && entry.path == current;
                    let entry_icon: AnyElement = if dir {
                        icon("folder", px(16.), theme.muted_foreground).into_any_element()
                    } else {
                        let (glyph, light, dark) = crate::file_icons::file_icon(&entry.path);
                        icon(
                            glyph,
                            px(16.),
                            rgb(if theme.is_dark() { dark } else { light }).into(),
                        )
                        .into_any_element()
                    };
                    rows.push(
                        item(SharedString::from(format!("crumb-entry-{index}")))
                            .cursor_pointer()
                            .when(highlight == Some(index), |row| row.bg(hover))
                            .hover(move |style| style.bg(hover))
                            .child(entry_icon)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .when(entry.ignored, |label| {
                                        label.text_color(theme.muted_foreground)
                                    })
                                    .child(entry.name().to_owned()),
                            )
                            .when(dir, |row| {
                                row.child(icon("chevron-right", px(16.), theme.muted_foreground))
                            })
                            .when(is_current, |row| {
                                row.child(div().size(px(6.)).rounded_full().bg(theme.foreground))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if dir {
                                    this.crumb_menu_dir(&path, cx);
                                } else {
                                    this.open_path(&path, cx);
                                }
                            }))
                            .into_any_element(),
                    );
                }
            }
        }
        popup(theme)
            .id("crumb-menu")
            .track_focus(&self.crumb_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.crumb_key(event.keystroke.key.as_str(), window, cx) {
                    cx.stop_propagation();
                }
            }))
            .min_w(px(160.))
            .max_h(px(360.))
            .p_1()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.crumb_menu = None;
                cx.notify();
            }))
            .children(rows)
            .into_any_element()
    }

    /// Pierre's editor, read-only: numbers, the caret line, wrapped or scrolled sideways.
    fn code(
        &mut self,
        text: &Arc<Text>,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = CodeColors::of(theme);
        let wrap = self.word_wrap(cx);
        let number_w = CodeGutter::new(theme, text.lines.len()).width;
        let palette = crate::highlight::palette();
        let text = text.clone();
        let last = text.lines.len().saturating_sub(1);
        // The caret line shows while the editor has focus, as Pierre's editor draws it.
        let active = if self.code_focus.is_focused(window) {
            self.active_line
        } else {
            0
        };
        let panel = cx.entity().downgrade();
        let scroll_x = self.scroll_x;
        let widest = text
            .lines
            .iter()
            .map(|l| l.chars().count())
            .max()
            .unwrap_or(0) as f32
            * CH;
        let state = self.code.clone();
        div()
            .id("files-code")
            .group("files-code")
            .track_focus(&self.code_focus)
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .font_family(MONO_FONT)
            .text_size(px(CODE_SIZE))
            .line_height(px(LINE_HEIGHT))
            .child(
                list(state.clone(), move |index, _, _| {
                    let line = text.lines.get(index).map(String::as_str).unwrap_or("");
                    let names = text.names.get(index).map_or(&[][..], Vec::as_slice);
                    let content = crate::diff::view::highlighted(
                        line,
                        names,
                        &[],
                        colors.bg,
                        palette.as_ref(),
                    );
                    let is_active = index + 1 == active;
                    let panel = panel.clone();
                    let scroll_panel = panel.clone();
                    div()
                        .id(("code-line", index))
                        .flex()
                        .w_full()
                        .bg(colors.bg)
                        .when(index == 0, Styled::pt_2)
                        .when(index == last, Styled::pb_2)
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            let _ = panel.update(cx, |this, cx| {
                                this.active_line = index + 1;
                                cx.notify();
                            });
                        })
                        .when(!wrap, |row| {
                            row.on_scroll(move |event: &ScrollEvent, window, cx| {
                                let delta = event.delta.pixel_delta(window.line_height());
                                let dx = if event.modifiers.shift && delta.x == px(0.) {
                                    delta.y
                                } else {
                                    delta.x
                                };
                                if dx == px(0.) {
                                    return;
                                }
                                cx.stop_propagation();
                                let _ = scroll_panel.update(cx, |this, cx| {
                                    let next = (this.scroll_x - f32::from(dx)).clamp(0., widest);
                                    if (next - this.scroll_x).abs() > 0.1 {
                                        this.scroll_x = next;
                                        cx.notify();
                                    }
                                });
                            })
                        })
                        .child(
                            // The gutter's caret-line band stops 2px short of the text's.
                            div()
                                .flex()
                                .w_full()
                                .min_h(px(LINE_HEIGHT))
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(number_w - 2.))
                                        .mr(px(2.))
                                        .pr(px(CH - 2.))
                                        .text_right()
                                        .when(is_active, |n| n.bg(colors.active_number_bg))
                                        .text_color(if is_active {
                                            colors.active_number
                                        } else {
                                            colors.number
                                        })
                                        .child((index + 1).to_string()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .pl(px(CH))
                                        .when(is_active, |cell| cell.bg(colors.active_bg))
                                        .when(!wrap, |cell| {
                                            cell.overflow_hidden().whitespace_nowrap()
                                        })
                                        .child(
                                            div()
                                                .when(!wrap, |t| {
                                                    t.ml(px(-scroll_x)).whitespace_nowrap()
                                                })
                                                .child(content),
                                        ),
                                ),
                        )
                        .into_any_element()
                })
                .size_full(),
            )
            .into_any_element()
    }

    /// `PreviewImageContent`: the size and zoom row, then the image fitted with 16px around it.
    fn image(
        &mut self,
        picture: &Arc<Picture>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fit = self.image_fit(picture);
        let scale = self.zoom.unwrap_or(fit);
        let hover = theme.accent;
        let zoom_button = |id: &'static str,
                           glyph: &'static str,
                           label: &'static str,
                           pressed: Option<bool>,
                           enabled: bool| {
            action(id, glyph, label, pressed, theme)
                .when(!enabled, |b| b.opacity(0.64).cursor_default())
        };
        let width = picture.width as f32 * scale;
        let height = picture.height as f32 * scale;
        let image = img(gpui_kit::ImageSource::Image(picture.image.clone()))
            .w(px(width))
            .h(px(height))
            .flex_none()
            .object_fit(ObjectFit::Fill);
        let viewport = self.image_viewport.clone();
        let entity = cx.entity().downgrade();
        let _ = hover;
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .min_h(px(40.))
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} × {}",
                        group_digits(picture.width),
                        group_digits(picture.height)
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                zoom_button("zoom-out", "minus", "Zoom out", None, scale > 0.05)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.zoom = Some((scale / 1.25).max(0.05));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .min_w(px(40.))
                                    .flex()
                                    .justify_center()
                                    .child(format!("{}%", (scale * 100.).round())),
                            )
                            .child(
                                zoom_button("zoom-in", "plus", "Zoom in", None, scale < 8.)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.zoom = Some((scale * 1.25).min(8.));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                zoom_button(
                                    "zoom-fit",
                                    "scan",
                                    "Fit image",
                                    Some(self.zoom.is_none()),
                                    true,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.zoom = None;
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                zoom_button(
                                    "zoom-actual",
                                    "maximize",
                                    "Actual image size",
                                    Some(self.zoom == Some(1.)),
                                    true,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.zoom = Some(1.);
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            )
            .child(
                div()
                    .id("files-image")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .child(
                        gpui_kit::canvas(
                            move |bounds, _, cx| {
                                // The pane's size, for the fit scale; a change re-renders once.
                                if viewport.get() != Some(bounds.size) {
                                    viewport.set(Some(bounds.size));
                                    let _ = entity.update(cx, |_, cx| cx.notify());
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .min_w_full()
                            .min_h_full()
                            .w(px(width + 32.))
                            .h(px(height + 32.))
                            .p_4()
                            .child(image),
                    ),
            )
            .into_any_element()
    }

    fn image_fit(&self, picture: &Picture) -> f32 {
        let Some(size) = self.image_viewport.get() else {
            return 1.;
        };
        let width = f32::from(size.width).floor();
        let height = f32::from(size.height).floor();
        1f32.min((width - 32.).max(1.) / picture.width.max(1) as f32)
            .min((height - 32.).max(1.) / picture.height.max(1) as f32)
    }

    fn file_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx).clone();
        let state = self.file.as_ref().map(|file| match &file.state {
            FileState::Loading => Body::Loading,
            FileState::Text(text) => Body::Text(text.clone()),
            FileState::Image(picture) => Body::Image(picture.clone()),
            FileState::Folder => Body::Folder,
            FileState::Error { message, attempted } => {
                Body::Error(message.clone(), attempted.clone())
            }
        });
        let _ = window;
        let markdown = self
            .target
            .path
            .as_deref()
            .is_some_and(|path| name_of(path).to_ascii_lowercase().ends_with(".md"));
        match state {
            Some(Body::Text(text)) if markdown && render_markdown(cx) => {
                rendered_markdown(&text, &theme)
            }
            Some(Body::Text(text)) => self.code(&text, &theme, window, cx),
            Some(Body::Image(picture)) => self.image(&picture, &theme, cx),
            Some(Body::Error(message, attempted)) => {
                let cwd = self.absolute("").unwrap_or_default();
                div()
                    .id("files-read-error")
                    // `scrollbar-gutter: stable both-edges` keeps 6px clear on each side.
                    .px(px(6.))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .my_auto()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .p_6()
                            .text_center()
                            .text_xs()
                            .line_height(px(19.5))
                            .child(div().text_color(theme.destructive).child(message))
                            .children(attempted.map(|attempted| {
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child("Attempted path")
                                    .child(
                                        div()
                                            .font_family(MONO_FONT)
                                            .text_color(theme.foreground)
                                            .child(break_all(&attempted)),
                                    )
                            }))
                            .child(workspace_note(&cwd, theme.muted_foreground)),
                    )
                    .into_any_element()
            }
            _ => div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(icon("loader-circle", px(24.), theme.muted_foreground))
                .into_any_element(),
        }
    }

    fn explorer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx).clone();
        let row = f32::from(self.panel_width.get().unwrap_or(px(540.)));
        let width = self
            .explorer_drag_width
            .unwrap_or_else(|| self.explorer_width(row));
        let border = if theme.is_dark() {
            theme.foreground.opacity(0.048)
        } else {
            theme.border.opacity(0.6)
        };
        let browser = self.browser(true, window, cx);
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(width))
            .h_full()
            .min_h_0()
            .border_l_1()
            .border_color(border)
            .bg(theme.background)
            .child(browser)
            .child(
                div()
                    .id("files-explorer-resize")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(-3.))
                    .w(px(6.))
                    .cursor_col_resize()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.explorer_drag = Some((f32::from(event.position.x), width));
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            )
            .into_any_element()
    }

    fn row_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (menu, _) = self.row_menu.as_ref()?;
        let pick = cx.entity();
        let hover = cx.entity();
        let dismiss = cx.entity();
        Some(crate::context_menu::render(
            menu,
            theme,
            move |id, window, cx| pick.update(cx, |this, cx| this.run_row_menu(id, window, cx)),
            move |target, _, cx| {
                hover.update(cx, |this, cx| {
                    if let Some((menu, _)) = this.row_menu.as_mut()
                        && menu.hover(target)
                    {
                        cx.notify();
                    }
                });
            },
            move |_, cx| {
                dismiss.update(cx, |this, cx| {
                    this.row_menu = None;
                    cx.notify();
                });
            },
        ))
    }

    /// Save file: the contents (or the image's bytes) to a path the user picks.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.file.as_ref().map(|file| file.path.clone()) {
            self.download(&path, cx);
        }
    }
}

enum Body {
    Loading,
    Text(Arc<Text>),
    Image(Arc<Picture>),
    Folder,
    Error(String, Option<String>),
}

struct RowState {
    selected: bool,
    /// The row's context menu is open: it keeps the focus tint without the ring.
    menu: bool,
    focused: bool,
    loading: bool,
    /// Shows every indent guide at Pierre's hover opacity.
    hovered: bool,
    /// The 1-based guide level drawn solid.
    solid: Option<usize>,
}

/// `t3code.renderMarkdown`: markdown files open rendered instead of as source.
fn render_markdown(cx: &mut gpui_kit::App) -> bool {
    crate::settings::store::client_value("renderMarkdown", cx)
        .as_bool()
        .unwrap_or(false)
}

/// `ChunkedMarkdown`: the chat's markdown in a `max-w-4xl px-6` column, 6px gutters each side.
pub(crate) fn rendered_markdown(text: &Text, theme: &Theme) -> AnyElement {
    div()
        .id("files-markdown")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .px(px(6.))
        .py_5()
        .child(
            div()
                .mx_auto()
                .max_w(px(896.))
                .px_6()
                .pb_5()
                .text_sm()
                .text_color(theme.foreground)
                .child(
                    crate::thread_view::chat_markdown(
                        "files-markdown-text",
                        text.contents.clone(),
                        theme,
                    )
                    .markdown_extensions(crate::code_block::extensions()),
                ),
        )
        .into_any_element()
}

/// CSS `break-all`: a zero-width space after each character lets the wrap fall anywhere.
fn break_all(text: &str) -> String {
    text.chars().flat_map(|c| [c, '\u{200b}']).collect()
}

/// "Workspace folder: <cwd>. …" with the folder in the mono font, as the web's inline `<code>`.
fn workspace_note(cwd: &str, color: Hsla) -> StyledText {
    let (lead, path) = ("Workspace folder: ", break_all(cwd));
    let tail = ". Check the link's path or locate the file in Files.";
    let run = |len, family: &'static str| TextRun {
        len,
        font: gpui_kit::font(family),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let runs = vec![
        run(lead.len(), crate::assets::UI_FONT),
        run(path.len(), MONO_FONT),
        run(tail.len(), crate::assets::UI_FONT),
    ];
    StyledText::new(format!("{lead}{path}{tail}")).with_runs(runs)
}

/// One tree row: chevron or file icon, the name, the selection, focus ring and hover.
fn row_element(
    index: usize,
    row: &Row,
    state: RowState,
    theme: &Theme,
    panel: WeakEntity<FilesPanel>,
) -> AnyElement {
    let fg = theme.foreground;
    let hover = fg.opacity(0.07);
    let indent = ROW_PAD + row.depth as f32 * LEVEL;
    let glyph: AnyElement = if row.dir {
        let name = if state.loading {
            "loader-circle"
        } else if row.expanded {
            "chevron-down"
        } else {
            "chevron-right"
        };
        icon(
            name,
            px(16.),
            if state.selected {
                fg
            } else {
                theme.muted_foreground
            },
        )
        .when(state.loading, |glyph| glyph.opacity(0.6))
        .into_any_element()
    } else {
        let (glyph, light, dark) = crate::file_icons::file_icon(&row.path);
        icon(
            glyph,
            px(16.),
            rgb(if theme.is_dark() { dark } else { light }).into(),
        )
        .into_any_element()
    };
    // Pierre trees draw focus in its own blue (`--trees-focus-ring-color`), not the theme ring.
    let ring: Hsla = rgb(0x00_9f_ff).into();
    let activate = row.clone();
    let open_kept = row.clone();
    let click_panel = panel.clone();
    div()
        .id(("file-row", index))
        .relative()
        .w_full()
        .flex()
        .items_center()
        .gap(px(ICON_GAP))
        .h(px(ROW_HEIGHT))
        .pl(px(indent))
        .pr(px(ROW_PAD))
        .rounded(px(6.))
        .text_size(px(12.))
        .text_color(if row.ignored {
            theme.muted_foreground
        } else {
            fg
        })
        .cursor_pointer()
        .when(state.focused, |r| {
            r.border_1().border_color(ring).pl(px(indent - 1.))
        })
        .when(state.menu, |r| r.bg(ring.opacity(0.08)))
        .when(state.selected, |r| r.bg(fg.opacity(0.12)))
        .when(!state.selected && !state.focused && !state.menu, |r| {
            r.hover(move |s| s.bg(hover))
        })
        .children((1..=row.depth).filter_map(|level| {
            let opacity = if state.solid == Some(level) {
                1.
            } else if state.hovered {
                0.75
            } else {
                return None;
            };
            Some(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(ROW_PAD + (level as f32 - 1.) * LEVEL + 7.))
                    .w(px(1.))
                    .bg(fg.opacity(0.14 * opacity)),
            )
        }))
        .child(glyph)
        .child(
            // A merged chain's segments, `" / "` apart with Pierre's 2px gaps.
            div().flex().flex_1().min_w_0().gap(px(2.)).children(
                row.label.split('/').enumerate().map(|(index, segment)| {
                    div()
                        .flex()
                        .min_w_0()
                        .gap(px(2.))
                        .when(index > 0, |part| part.child(div().flex_none().child("/")))
                        .child(div().min_w_0().truncate().child(segment.to_owned()))
                }),
            ),
        )
        .on_mouse_down(MouseButton::Right, {
            let row = row.clone();
            let panel = panel.clone();
            move |event, window, cx| {
                cx.stop_propagation();
                let _ = panel.update(cx, |this, cx| {
                    window.focus(&this.focus, cx);
                    this.open_row_menu(row.clone(), event.position, cx);
                });
            }
        })
        .on_click(move |event, window, cx| {
            let kept = event.click_count() >= 2;
            let row = if kept {
                open_kept.clone()
            } else {
                activate.clone()
            };
            let _ = click_panel.update(cx, |this, cx| {
                window.focus(&this.focus, cx);
                if kept && row.dir {
                    return;
                }
                this.focus_code = !row.dir && !super::is_image(&row.path);
                this.activate(&row, kept, cx);
            });
        })
        .into_any_element()
}

pub(crate) fn group_digits(value: impl ToString) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, c) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl Render for FilesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        if std::mem::take(&mut self.focus_search) {
            self.search.update(cx, |input, cx| input.focus(window, cx));
        }
        if std::mem::take(&mut self.focus_code) {
            window.focus(&self.code_focus, cx);
        }
        if std::mem::take(&mut self.focus_crumb) {
            window.focus(&self.crumb_focus, cx);
        }
        if let Some((start_x, start_width)) = self.explorer_drag {
            let entity = cx.entity();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                entity.update(cx, |this, cx| {
                    let row = f32::from(this.panel_width.get().unwrap_or(px(540.)));
                    let max = (row - 256.).clamp(160., 560.);
                    let next =
                        (start_width + (start_x - f32::from(event.position.x))).clamp(160., max);
                    this.explorer_drag_width = Some(next);
                    cx.notify();
                });
            });
            let entity = cx.entity();
            window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                entity.update(cx, |this, cx| {
                    this.explorer_drag = None;
                    if let Some(width) = this.explorer_drag_width.take() {
                        this.save_explorer_width(width, cx);
                    }
                    cx.notify();
                });
            });
        }
        let folder = self.target.path.is_none()
            || matches!(
                self.file.as_ref().map(|f| &f.state),
                Some(FileState::Folder)
            );
        let header = !folder || self.target.trail.is_some() || self.target.path.is_some();
        let width_cell = self.panel_width.clone();
        let entity = cx.entity().downgrade();
        let measure = gpui_kit::canvas(
            move |bounds, _, cx| {
                if width_cell.get() != Some(bounds.size.width) {
                    width_cell.set(Some(bounds.size.width));
                    let _ = entity.update(cx, |_, cx| cx.notify());
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let root = div()
            .id("files-surface")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(measure);
        if folder {
            let browser = self.browser(false, window, cx);
            return root
                .when(header, |root| root.child(self.subheader(&theme, cx)))
                .child(browser)
                .children(self.row_menu(&theme, cx));
        }
        let body = self.file_body(window, cx);
        let explorer = self.explorer_open.then(|| self.explorer(window, cx));
        root.child(self.subheader(&theme, cx))
            .children(self.row_menu(&theme, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .child(body),
                    )
                    .children(explorer),
            )
    }
}
