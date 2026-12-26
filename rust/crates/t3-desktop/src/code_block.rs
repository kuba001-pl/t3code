//! Fenced code blocks in chat markdown (`MarkdownCodeBlock.tsx`): a rounded card with a header
//! (the language's file icon on the left; wrap and copy on the right) over the highlighted code.
//!
//! The card is a custom block node: its code renders in a nested text view whose own code block
//! carries the syntax highlighting (the app's pierre palette) and text selection, with its frame
//! stripped so the card draws the one surface.

use std::hash::{Hash, Hasher};
use std::sync::LazyLock;
use std::time::Duration;

use gpui_kit::component::text::{
    MarkdownExtensions, MarkdownNode, TextView, TextViewStyle, markdown_ast,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, ElementId, InteractiveElement, IntoElement, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, StyleRefinement, Styled, Window, div,
    px, rgb,
};

use crate::i18n::t;
use crate::prefs::mono_font;
use crate::prefs::{code_size, dp};
use crate::theme::{Theme, radius};
use crate::ui::Tipped as _;
use crate::ui::{icon, theme};

const NODE: &str = "t3-code-block";
/// `useCopyToClipboard({ timeout: 1200 })`.
const COPIED_FOR: Duration = Duration::from_millis(1200);

struct Code {
    lang: SharedString,
    code: SharedString,
    /// The fence has its end; until then the block is still being written.
    closed: bool,
}

/// The chat markdown extensions: fenced code becomes a [`Code`] card. Built once: a new set
/// carries a new parser revision, which would make every text view parse again.
pub fn extensions() -> MarkdownExtensions {
    static SETS: Sets = LazyLock::new(|| [false, true].map(|math| build(math, true)));
    SETS[usize::from(crate::prefs::math())].clone()
}

/// [`extensions`] plus the chips a sent message shows for its files, threads, models and skills.
pub fn message_extensions() -> MarkdownExtensions {
    static SETS: Sets = LazyLock::new(|| {
        [false, true].map(|math| build(math, false).plugin(crate::chips::ChipLinks))
    });
    SETS[usize::from(crate::prefs::math())].clone()
}

/// Without formulas, and with them.
type Sets = LazyLock<[MarkdownExtensions; 2]>;

/// `links`: a link labelled with its file is a chip, which [`crate::chips::ChipLinks`] sees to in
/// sent messages.
fn build(math: bool, links: bool) -> MarkdownExtensions {
    let base = crate::chat_images::extend(crate::callouts::extend(MarkdownExtensions::default()));
    let base = crate::codex_directives::extend(base);
    let base = if math {
        crate::math::extend(base)
    } else {
        base
    };
    base.block_parser(|node, _| {
        let markdown_ast::Node::Code(code) = node else {
            return None;
        };
        let lang = code.lang.clone().unwrap_or_default().to_ascii_lowercase();
        Some(
            MarkdownNode::new(
                NODE,
                Code {
                    lang: lang.into(),
                    code: code.value.clone().into(),
                    closed: code
                        .position
                        .as_ref()
                        .is_some_and(|at| at.end.line > at.start.line + code.value.lines().count()),
                },
            )
            .text(code.value.clone()),
        )
    })
    .block_renderer(NODE, render)
    .plugin(crate::file_link::FileLinks { links })
    .plugin(crate::link_icon::LinkIcons)
    .link_lead(crate::link_icon::lead)
}

/// `syntheticFileNameForLanguageId`, for the header icon.
fn file_name_for(lang: &str) -> String {
    if lang == "dockerfile" {
        return "Dockerfile".into();
    }
    let ext = match lang {
        "bash" | "shell" | "shellscript" => "sh",
        "csharp" => "cs",
        "elixir" => "ex",
        "haskell" => "hs",
        "javascript" => "js",
        "kotlin" => "kt",
        "markdown" => "md",
        "plaintext" => "txt",
        "powershell" => "ps1",
        "python" => "py",
        "ruby" => "rb",
        "rust" => "rs",
        "typescript" => "ts",
        "yaml" => "yml",
        other => other,
    };
    format!("file.{ext}")
}

fn render(node: &MarkdownNode, window: &mut Window, cx: &mut App) -> AnyElement {
    let Some(data) = node.data::<Code>() else {
        return div().into_any_element();
    };
    let theme = theme(cx).clone();
    let key = {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        data.lang.hash(&mut hasher);
        data.code.hash(&mut hasher);
        node.source_range()
            .map(|range| range.start)
            .hash(&mut hasher);
        hasher.finish()
    };
    let id = move |part: &str| ElementId::Name(format!("code-{key:x}-{part}").into());
    let wrapped = window.use_keyed_state(id("wrap"), cx, |_, cx| crate::files::view::word_wrap(cx));
    let copied = window.use_keyed_state(id("copied"), cx, |_, _| false);
    let sideways = window.use_keyed_state(id("sideways"), cx, |_, _| ScrollHandle::default());
    let sideways = sideways.read(cx).clone();
    let is_wrapped = *wrapped.read(cx);
    let is_copied = *copied.read(cx);

    let (file_icon, light, dark) = crate::file_icons::file_icon(&file_name_for(&data.lang));
    let title = if file_icon == "pierre-default" {
        // No specific icon: the language itself, in mono `text-2xs`.
        div()
            .font_family(mono_font())
            .text_size(dp(11.))
            .truncate()
            .child(data.lang.clone())
            .into_any_element()
    } else {
        icon(
            file_icon,
            dp(14.),
            rgb(if theme.is_dark() { dark } else { light }).into(),
        )
        .into_any_element()
    };

    let button = |name: &str, glyph: &'static str, pressed: bool, theme: &Theme| {
        let hover = theme.accent;
        div()
            .id(id(name))
            .flex()
            .items_center()
            .justify_center()
            .size(dp(24.))
            .rounded(radius())
            .cursor_pointer()
            .when(pressed, |button| button.bg(secondary(theme)))
            .hover(move |style| style.bg(hover))
            .child(icon(
                glyph,
                dp(12.),
                if pressed {
                    theme.foreground
                } else {
                    theme.muted_foreground
                },
            ))
    };
    let wrap_button = button("wrap-button", "wrap-text", is_wrapped, &theme)
        .tip(if is_wrapped {
            t("Disable line wrap")
        } else {
            t("Wrap lines")
        })
        .on_click({
            let wrapped = wrapped.clone();
            move |_, _, cx| {
                wrapped.update(cx, |wrapped, cx| {
                    *wrapped = !*wrapped;
                    cx.notify();
                });
            }
        });
    let copy_button = button(
        "copy-button",
        if is_copied { "check" } else { "copy" },
        false,
        &theme,
    )
    .tip(if is_copied {
        t("Copied")
    } else {
        t("Copy code")
    })
    .on_click({
        let code = data.code.to_string();
        move |_, _, cx| {
            let text = code.strip_suffix('\n').unwrap_or(&code).to_owned();
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            copied.update(cx, |copied, cx| {
                *copied = true;
                cx.notify();
            });
            let copied = copied.downgrade();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(COPIED_FOR).await;
                let _ = copied.update(cx, |copied, cx| {
                    *copied = false;
                    cx.notify();
                });
            })
            .detach();
        }
    });

    let drawable = &*data.lang == "mermaid" && data.closed && !data.code.trim().is_empty();
    let source = window.use_keyed_state(id("source"), cx, |_, _| false);
    // Find opens the code a match is in.
    if drawable && !*source.read(cx) && crate::find::is_selected(node.source_range()) {
        source.update(cx, |source, _| *source = true);
    }
    let shows_source = *source.read(cx);
    let view_button = drawable.then(|| {
        let (glyph, label) = if shows_source {
            ("workflow", t("Show diagram"))
        } else {
            ("code", t("Show code"))
        };
        button("view-button", glyph, false, &theme)
            .tip(label)
            .on_click(move |_, _, cx| {
                source.update(cx, |source, cx| {
                    *source = !*source;
                    cx.notify();
                });
            })
    });
    if drawable && !shows_source {
        let diagram = window.use_keyed_state(id("diagram"), cx, |_, cx| {
            crate::preview::diagram::DiagramView::new(data.code.clone(), cx)
        });
        return div()
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(dp(2.))
                    .pt(dp(6.))
                    .pr(dp(6.))
                    .children(view_button)
                    .child(copy_button),
            )
            .child(diagram)
            .into_any_element();
    }

    // The code: a nested text view whose code block is bare (the card draws the surface).
    let longest_ticks = data
        .code
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest_ticks.max(2) + 1);
    let source = format!(
        "{fence}{}\n{}\n{fence}",
        data.lang,
        data.code.trim_end_matches('\n')
    );
    let mut code_style = StyleRefinement::default()
        .bg(gpui_kit::transparent_black())
        .px(dp(14.4))
        .py(dp(12.8))
        .text_size(code_size())
        .line_height(code_size() * 1.375)
        .font_family(mono_font());
    code_style.border_widths.top = Some(px(0.).into());
    code_style.border_widths.bottom = Some(px(0.).into());
    code_style.border_widths.left = Some(px(0.).into());
    code_style.border_widths.right = Some(px(0.).into());
    let text = crate::find::card_text(
        &format!("code-{key:x}"),
        &source,
        node.source_range(),
        &sideways,
        window,
        cx,
    );
    let code = TextView::new(&text)
        .style(TextViewStyle::default().code_block(code_style))
        // An (empty) action slot keeps the nested block from drawing its own language label.
        .code_block_actions(|_, _, _| div())
        .text_color(theme.foreground)
        .when(!is_wrapped, Styled::whitespace_nowrap);
    let body = if is_wrapped {
        div().child(code).into_any_element()
    } else {
        div()
            .id(id("scroll"))
            .overflow_x_scroll()
            .track_scroll(&sideways)
            .child(code)
            .into_any_element()
    };

    // The block's gap below comes from the text view, like every other block's.
    div()
        .rounded(radius())
        .border_1()
        .border_color(theme.code_block_border)
        .bg(theme.code_block)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .pt(dp(6.))
                .pr(dp(6.))
                .pl_3()
                .text_color(theme.foreground.opacity(0.72))
                .child(title)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(dp(2.))
                        .child(wrap_button)
                        .children(view_button)
                        .child(copy_button),
                ),
        )
        .child(body)
        .into_any_element()
}

/// `--secondary`: white 3% on dark, zinc-50 on light.
pub fn secondary(theme: &Theme) -> gpui_kit::Hsla {
    if theme.is_dark() {
        gpui_kit::white().opacity(0.03)
    } else {
        rgb(0xfa_fa_fa).into()
    }
}

#[cfg(test)]
mod tests {
    use super::file_name_for;

    #[test]
    fn languages_map_to_the_web_synthetic_file_names() {
        assert_eq!(file_name_for("typescript"), "file.ts");
        assert_eq!(file_name_for("ts"), "file.ts");
        assert_eq!(file_name_for("bash"), "file.sh");
        assert_eq!(file_name_for("dockerfile"), "Dockerfile");
    }
}
