//! The diff's file tree (`DiffFileTree.tsx` over `@pierre/trees`): the shown files by folder,
//! single-child folders flattened, each file coloured by its change with its status letter;
//! clicking a file reveals it in the code view.

use std::collections::BTreeMap;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, rgb,
};

use super::patch::Change;
use super::{DiffPanel, Entry};
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

/// `--trees-git-*` colours (dark, light).
fn status_color(change: Change, theme: &Theme) -> Hsla {
    let (dark, light) = match change {
        Change::Added => (0x00_ca_b1, 0x16_a9_94),
        Change::Deleted => (0xff_67_62, 0xff_2e_3f),
        Change::Modified | Change::Renamed => (0x08_c0_ef, 0x1c_a1_c7),
    };
    rgb(if theme.is_dark() { dark } else { light }).into()
}

fn status_letter(change: Change) -> &'static str {
    match change {
        Change::Added => "A",
        Change::Deleted => "D",
        Change::Renamed => "R",
        Change::Modified => "M",
    }
}

/// A folder: its children in first-appearance order.
#[derive(Default)]
struct Folder {
    folders: BTreeMap<usize, (String, Folder)>,
    files: Vec<(usize, usize)>,
    order: Vec<(usize, bool, usize)>,
}

struct Row {
    depth: usize,
    /// A folder's full path (`dir/`) and label, or a file's entry index.
    folder: Option<(String, String)>,
    file: Option<usize>,
}

fn build(entries: &[Entry]) -> Folder {
    let mut root = Folder::default();
    for (index, entry) in entries.iter().enumerate() {
        let mut folder = &mut root;
        let segments: Vec<&str> = entry.path.split('/').collect();
        let mut prefix = String::new();
        for segment in &segments[..segments.len() - 1] {
            prefix.push_str(segment);
            prefix.push('/');
            let existing = folder
                .folders
                .iter()
                .find(|(_, (name, _))| name == segment)
                .map(|(key, _)| *key);
            let key = match existing {
                Some(key) => key,
                None => {
                    let key = folder.order.len();
                    folder.order.push((index, true, key));
                    folder
                        .folders
                        .insert(key, ((*segment).to_owned(), Folder::default()));
                    key
                }
            };
            folder = &mut folder.folders.get_mut(&key).expect("folder").1;
        }
        let key = folder.order.len();
        folder.order.push((index, false, key));
        folder.files.push((key, index));
    }
    root
}

/// The visible rows: folders with one child folder and no files join (`flattenEmptyDirectories`).
fn rows(
    folder: &Folder,
    depth: usize,
    prefix: &str,
    collapsed: &std::collections::HashSet<String>,
    out: &mut Vec<Row>,
) {
    for (_, is_folder, key) in &folder.order {
        if *is_folder {
            let (name, mut child) = folder
                .folders
                .get(key)
                .map(|(n, f)| (n.clone(), f))
                .expect("folder");
            let mut label = name.clone();
            let mut path = format!("{prefix}{name}/");
            while child.files.is_empty() && child.folders.len() == 1 {
                let (_, (next, grandchild)) = child.folders.iter().next().expect("one folder");
                label = format!("{label}/{next}");
                path = format!("{path}{next}/");
                child = grandchild;
            }
            out.push(Row {
                depth,
                folder: Some((path.clone(), label)),
                file: None,
            });
            if !collapsed.contains(&path) {
                rows(child, depth + 1, &path, collapsed, out);
            }
        } else if let Some((_, index)) = folder.files.iter().find(|(k, _)| k == key) {
            out.push(Row {
                depth,
                folder: None,
                file: Some(*index),
            });
        }
    }
}

/// The changes below a folder, for its status dot.
fn folder_change(entries: &[Entry], path: &str) -> Option<Change> {
    let mut changes = entries
        .iter()
        .filter(|entry| entry.path.starts_with(path))
        .map(|entry| entry.change);
    let first = changes.next()?;
    Some(if changes.all(|change| change == first) {
        first
    } else {
        Change::Modified
    })
}

pub fn render(
    panel: &DiffPanel,
    entries: &[Entry],
    theme: &Theme,
    cx: &mut Context<DiffPanel>,
) -> AnyElement {
    let tree = build(entries);
    let mut list = Vec::new();
    rows(&tree, 0, "", &panel.tree_folds, &mut list);
    let has_folders = list.iter().any(|row| row.folder.is_some());
    let all_expanded = panel.tree_folds.is_empty();
    // `--trees-hover-bg` and `--trees-selected-bg`: the text colour at 7% and 12%.
    let hover = theme.foreground.opacity(0.07);
    let selected_bg = theme.foreground.opacity(0.12);
    let selected = panel.selected_tree_path.clone();
    let rows: Vec<AnyElement> = list
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let indent = dp(23. + row.depth as f32 * 19.);
            let base = div()
                .id(("tree-row", index))
                .flex()
                .items_center()
                .h(dp(24.))
                .pl(indent)
                .pr(dp(16.))
                .text_size(dp(12.))
                .rounded(dp(6.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover));
            if let Some((path, label)) = row.folder {
                let open = !panel.tree_folds.contains(&path);
                // Folders carry the modified colour whatever changed inside.
                let dot = folder_change(entries, &path)
                    .map(|_| status_color(Change::Modified, theme).opacity(0.5));
                let toggle = path.clone();
                base.gap(dp(5.))
                    .child(icon(
                        if open {
                            "chevron-down"
                        } else {
                            "chevron-right"
                        },
                        dp(16.),
                        theme.muted_foreground,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.foreground)
                            .child(label),
                    )
                    .children(dot.map(|dot| div().size(dp(5.)).rounded_full().bg(dot)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.tree_folds.remove(&toggle) {
                            this.tree_folds.insert(toggle.clone());
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            } else {
                let entry = &entries[row.file.unwrap_or(0)];
                let (glyph, light, dark) = crate::file_icons::file_icon(&entry.path);
                let name: SharedString = entry
                    .path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&entry.path)
                    .to_owned()
                    .into();
                let color = status_color(entry.change, theme);
                let path = entry.path.clone();
                let is_selected = selected.as_deref() == Some(entry.path.as_str());
                base.gap(dp(4.))
                    .when(is_selected, |row| row.bg(selected_bg))
                    .child(icon(
                        glyph,
                        dp(16.),
                        rgb(if theme.is_dark() { dark } else { light }).into(),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(color)
                            .child(name),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(dp(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color)
                            .child(status_letter(entry.change)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.reveal(&path, cx)))
                    .into_any_element()
            }
        })
        .collect();
    let folders: Vec<String> = {
        let mut out = Vec::new();
        collect_folders(&tree, "", &mut out);
        out
    };
    div()
        .flex()
        .flex_col()
        .flex_none()
        .w(gpui_kit::relative(0.4))
        .h_full()
        .min_h_0()
        .border_l_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .h(dp(28.))
                .mb_3()
                .px_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(
                    div()
                        .px_1()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(t("Files")),
                )
                .child(div().ml_auto().child(entries.len().to_string()))
                .when(has_folders, |header| {
                    header.child(
                        div()
                            .id("tree-toggle-all")
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(dp(24.))
                            .rounded(dp(8.))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.accent))
                            .child(icon(
                                if all_expanded {
                                    "chevrons-down-up"
                                } else {
                                    "chevrons-up-down"
                                },
                                dp(14.),
                                theme.muted_foreground,
                            ))
                            .tip(if all_expanded {
                                t("Collapse all folders")
                            } else {
                                t("Expand all folders")
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.tree_folds.is_empty() {
                                    this.tree_folds.extend(folders.iter().cloned());
                                } else {
                                    this.tree_folds.clear();
                                }
                                cx.notify();
                            })),
                    )
                }),
        )
        .child(
            div()
                .id("diff-tree")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .children(rows),
        )
        .into_any_element()
}

fn collect_folders(folder: &Folder, prefix: &str, out: &mut Vec<String>) {
    for (name, child) in folder.folders.values() {
        let path = format!("{prefix}{name}/");
        out.push(path.clone());
        collect_folders(child, &path, out);
    }
}
