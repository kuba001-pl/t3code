//! Fenced code blocks in chat markdown (`MarkdownCodeBlock.tsx`): a rounded card with a header
//! (the language's file icon on the left; wrap and copy on the right) over the highlighted code.
//!
//! The card is a custom block node: its code renders in a nested text view whose own code block
//! carries the syntax highlighting (the app's pierre palette) and text selection, with its frame
//! stripped so the card draws the one surface.

use std::hash::{Hash, Hasher};
use std::time::Duration;

use gpui_kit::component::text::{
    MarkdownExtensions, MarkdownNode, TextView, TextViewStyle, markdown_ast,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, ElementId, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, StyleRefinement, Styled, Window, div, px, rgb,
};

use crate::assets::MONO_FONT;
use crate::theme::{RADIUS, Theme};
use crate::ui::{icon, theme};

const NODE: &str = "t3-code-block";
/// `useCopyToClipboard({ timeout: 1200 })`.
const COPIED_FOR: Duration = Duration::from_millis(1200);

struct Code {
    lang: SharedString,
    code: SharedString,
}

/// The chat markdown extensions: fenced code becomes a [`Code`] card. Built once: a new set
/// carries a new parser revision, which would make every text view parse again.
pub fn extensions() -> MarkdownExtensions {
    static EXTENSIONS: std::sync::LazyLock<MarkdownExtensions> = std::sync::LazyLock::new(build);
    EXTENSIONS.clone()
}

/// [`extensions`] plus the chips a sent message shows for its files, threads, models and skills.
pub fn message_extensions() -> MarkdownExtensions {
    static EXTENSIONS: std::sync::LazyLock<MarkdownExtensions> =
        std::sync::LazyLock::new(|| build().plugin(crate::chips::ChipLinks));
    EXTENSIONS.clone()
}

fn build() -> MarkdownExtensions {
    MarkdownExtensions::default()
        .block_parser(|node, _| {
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
                    },
                )
                .text(code.value.clone()),
            )
        })
        .block_renderer(NODE, render)
        .plugin(crate::file_link::FileLinks)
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
    // `settings.wordWrap` defaults on; the toggle overrides it for this block.
    let wrapped = window.use_keyed_state(id("wrap"), cx, |_, _| true);
    let copied = window.use_keyed_state(id("copied"), cx, |_, _| false);
    let is_wrapped = *wrapped.read(cx);
    let is_copied = *copied.read(cx);

    let (file_icon, light, dark) = crate::file_icons::file_icon(&file_name_for(&data.lang));
    let title = if file_icon == "pierre-default" {
        // No specific icon: the language itself, in mono `text-2xs`.
        div()
            .font_family(MONO_FONT)
            .text_size(px(10.))
            .truncate()
            .child(data.lang.clone())
            .into_any_element()
    } else {
        icon(
            file_icon,
            px(14.),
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
            .size(px(24.))
            .rounded(RADIUS)
            .cursor_pointer()
            .when(pressed, |button| button.bg(secondary(theme)))
            .hover(move |style| style.bg(hover))
            .child(icon(
                glyph,
                px(12.),
                if pressed {
                    theme.foreground
                } else {
                    theme.muted_foreground
                },
            ))
    };
    let wrap_button = button("wrap-button", "wrap-text", is_wrapped, &theme)
        .tooltip(crate::ui::tip(if is_wrapped {
            "Disable line wrap"
        } else {
            "Wrap lines"
        }))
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
    .tooltip(crate::ui::tip(if is_copied {
        "Copied"
    } else {
        "Copy code"
    }))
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
        .px(px(14.4))
        .py(px(12.8))
        .text_size(px(13.))
        .line_height(px(17.875))
        .font_family(MONO_FONT);
    code_style.border_widths.top = Some(px(0.).into());
    code_style.border_widths.bottom = Some(px(0.).into());
    code_style.border_widths.left = Some(px(0.).into());
    code_style.border_widths.right = Some(px(0.).into());
    let code = TextView::markdown(id("text"), source)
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
            .child(code)
            .into_any_element()
    };

    // The block's gap below comes from the text view, like every other block's.
    div()
        .rounded(RADIUS)
        .border_1()
        .when_else(
            theme.is_dark(),
            |card| {
                card.border_color(gpui_kit::transparent_black())
                    .bg(theme.foreground.opacity(0.0352))
            },
            |card| {
                card.border_color(theme.border.opacity(0.7))
                    .bg(secondary(&theme))
            },
        )
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .pt(px(6.))
                .pr(px(6.))
                .pl_3()
                .text_color(theme.foreground.opacity(0.72))
                .child(title)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .child(wrap_button)
                        .child(copy_button),
                ),
        )
        .child(body)
        .into_any_element()
}

/// `--secondary`: white 3% on dark, zinc-50 on light.
fn secondary(theme: &Theme) -> gpui_kit::Hsla {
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
