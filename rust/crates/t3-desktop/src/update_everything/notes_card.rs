//! What the release on offer changes (`SidebarUpdateReleaseNotes.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Div, FontWeight, HighlightStyle, InteractiveElement as _, IntoElement,
    ParentElement as _, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, StyledText, Window, div,
};

use crate::app_update::{self, State};
use crate::i18n::{around, t};
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::icon;

const NOW_DAY_MS: i64 = 86_400_000;

/// `formatReleaseAge`: a feed names a time, a nightly version only its day.
fn age(released_at: &str, now: i64) -> String {
    let is_day = released_at.len() == 10 && released_at.as_bytes()[4] == b'-';
    if !is_day {
        return crate::time::relative_ago(released_at, now);
    }
    let day = crate::time::parse_iso(&format!("{released_at}T00:00:00.000Z"));
    let days = day.map_or(0, |day| {
        now.div_euclid(NOW_DAY_MS) - day.div_euclid(NOW_DAY_MS)
    });
    match days {
        ..=0 => t("today").to_owned(),
        days => tr!("{days}d ago", days),
    }
}

fn dated(version: &str, released_at: Option<&String>, now: i64) -> String {
    match released_at {
        Some(at) => format!("{version} · {}", age(at, now)),
        None => version.to_owned(),
    }
}

/// `ReleaseLink`.
fn link(id: String, label: String, url: String, theme: &Theme) -> Stateful<Div> {
    let lit = theme.foreground;
    let group = SharedString::from(id.clone());
    div()
        .id(SharedString::from(id))
        .group(group.clone())
        .flex()
        .items_center()
        .self_start()
        .gap_1()
        .mt_1()
        .cursor_pointer()
        .text_color(theme.muted_foreground)
        .hover(move |style| style.text_color(lit).underline())
        .child(label)
        .child(
            icon("external-link", dp(12.), theme.muted_foreground)
                .group_hover(group, move |style| style.text_color(lit)),
        )
        .on_click(move |_, _, cx| cx.open_url(&url))
}

/// One change; written summaries begin it with a few bold words.
fn item(text: &str, theme: &Theme) -> Div {
    let bold = text
        .strip_prefix("**")
        .and_then(|rest| rest.split_once("** "));
    let words = match bold.filter(|(bold, rest)| !bold.contains('*') && !rest.is_empty()) {
        Some((bold, rest)) => {
            let strong = HighlightStyle {
                font_weight: Some(FontWeight::BOLD),
                ..Default::default()
            };
            let text = format!("{bold} {rest}");
            StyledText::new(text).with_highlights([(0..bold.len(), strong)])
        }
        None => StyledText::new(text.to_owned()),
    };
    let ink = theme.foreground.opacity(0.9);
    div()
        .relative()
        .pl_4()
        .text_color(ink)
        .child(
            div()
                .absolute()
                .left(dp(6.))
                .top(dp(8.))
                .size(dp(4.))
                .rounded_full()
                .bg(ink),
        )
        .child(words)
}

pub fn card(state: &State, scroll: &ScrollHandle, theme: &Theme, window: &Window) -> AnyElement {
    let now = crate::time::now_ms();
    let version = state.version();
    let released_at = (state.release_notes.iter())
        .find(|note| Some(note.version.as_str()) == version)
        .and_then(|note| note.released_at.as_ref());
    let head = div()
        .flex_none()
        .px_1()
        .child(
            div()
                .text_size(dp(14.))
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .child(state.card_title()),
        )
        .children(version.map(|version| {
            div()
                .mt(dp(2.))
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(dated(version, released_at, now))
        }));
    let sections = state.release_notes.iter().enumerate().map(|(at, note)| {
        let omitted = note.total_items.saturating_sub(note.items.len());
        let label = match (&note.stats, omitted) {
            (Some(stats), _) => stats.clone(),
            (None, 0) => t("View release on GitHub").to_owned(),
            (None, count) => tr!("{count} more changes on GitHub", count),
        };
        let is_written = note.stats.is_some() || note.intro.is_some();
        let title = if is_written {
            let is_older = Some(note.version.as_str()) != version;
            is_older.then(|| {
                div()
                    .mb_1()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(dated(&note.version, note.released_at.as_ref(), now))
            })
        } else {
            let title = match at {
                0 => t("What's changed").to_owned(),
                _ => around(tr_pieces!("Changes in {}", _ = note.version)).concat(),
            };
            Some(
                div()
                    .mb_2()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
        };
        div()
            .flex()
            .flex_col()
            .when(at > 0, gpui_kit::Styled::mt_4)
            .children(title)
            .map(|section| match &note.intro {
                Some(intro) => section.child(div().child(intro.clone())),
                None if note.items.is_empty() => section,
                None => section.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(dp(6.))
                        .children(note.items.iter().map(|text| item(text, theme))),
                ),
            })
            .children(
                note.footer
                    .clone()
                    .map(|footer| div().mt_2().font_weight(FontWeight::SEMIBOLD).child(footer)),
            )
            .child(link(
                format!("release-{}", note.version),
                label,
                app_update::release_url(Some(&note.version)),
                theme,
            ))
    });
    let older = state.omitted_release_count;
    let older = (older > 0).then(|| {
        let label = tr!("{count} older releases on GitHub", count = older);
        let url = app_update::release_url(None);
        div()
            .flex()
            .flex_col()
            .mt_3()
            .child(link("releases-older".to_owned(), label, url, theme))
    });
    let room = window.viewport_size();
    div()
        .flex()
        .flex_col()
        .max_w(dp(384.).min(room.width - dp(32.)))
        .text_xs()
        .line_height(dp(20.))
        .text_color(theme.foreground)
        .child(head)
        .child(
            div()
                .group("release-notes")
                .relative()
                .flex()
                .flex_col()
                .min_h_0()
                .child(
                    div()
                        .id("release-notes")
                        .flex()
                        .flex_col()
                        .min_h_0()
                        .max_h(dp(448.).min(room.height - dp(96.)))
                        .overflow_y_scroll()
                        .track_scroll(scroll)
                        .px_1()
                        .pt_3()
                        .pb_1()
                        .children(sections)
                        .children(older),
                )
                .child(crate::ui::scrollbar(scroll, "release-notes", theme)),
        )
        .into_any_element()
}
