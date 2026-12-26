//! Settings > About > "Update track" (`AboutVersionSection`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div,
};
use serde_json::Value;

use super::plan::{Host, awaits_track};
use super::{OpenUpdates, is_running, managed_denial, of};
use crate::app_update::{self, State, Track};
use crate::i18n::{meaning, t};
use crate::prefs::dp;
use crate::session::Session;
use crate::settings::lock;
use crate::settings::pages::Choice;
use crate::settings::widgets::{self, Part, Row};
use crate::settings::{SettingsView, title};
use crate::theme::Theme;

/// A change that failed part way leaves this app on the other track. One whose updates are off
/// cannot move, so it is not counted.
pub fn is_app_off_track(state: &State) -> bool {
    state.enabled && Track::own() != state.channel
}

/// Who allows no nightly releases on this computer.
fn nightly_denial(session: &Session) -> Option<&str> {
    let policy = &session.primary().server_config["managedPolicy"];
    let is_denied = policy["limits"]["updates"]["allowNightly"] == false;
    is_denied.then(|| policy["organization"].as_str().unwrap_or_default())
}

fn track_name(track: Track) -> Value {
    Value::from(track.tag())
}

pub fn track_row(
    view: &SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let state = app_update::of(cx)?.read(cx).state.clone();
    let session = view.host.clone();
    let host = session.read(cx);
    let current = state.channel;
    let denied = nightly_denial(host)
        .map(|organization| tr!("{organization} manages T3 Code updates.", organization));
    let managed = managed_denial(host);
    let hosts = Host::all(host);
    let waiting = hosts.iter().filter(|host| awaits_track(host, current));
    let waiting = waiting.count() + usize::from(is_app_off_track(&state));
    let is_locked = is_running(cx) || of(cx).is_some_and(|all| all.read(cx).is_asking);
    let row = Row::new(title("update-track")).reset(lock::only_locked(managed));
    let row = match denied.as_ref() {
        Some(policy) if current == Track::Nightly => row.description(tr!(
            "{policy} Nightly builds are not available; switch to Stable to keep getting updates.",
            policy
        )),
        Some(policy) => {
            row.description(tr!("{policy} Nightly builds are not available.", policy))
        }
        None if waiting > 0 => {
            let track = current.other().label();
            let text = tr!("{count} machines still run {track}.", count = waiting, track);
            let review = div()
                .id("update-track-review")
                .px(dp(8.))
                .text_color(theme.foreground)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .child(meaning(0xe39a_5751_4be0_28e9, "Review"))
                .map(|button| match is_running(cx) {
                    true => button.opacity(0.64),
                    false => button
                        .cursor_pointer()
                        .hover(gpui_kit::Styled::underline)
                        .on_click(move |_, _, cx| {
                            session.update(cx, |_, cx| cx.emit(OpenUpdates(Some(current))));
                        }),
                });
            row.description_element(widgets::with_links([
                Part::Words(format!("{text} ")),
                Part::Link(review.into_any_element()),
            ]))
        }
        None => row.description(t(
            "Switches this app and every connected machine whose database the target release supports.",
        )),
    };
    let mut nightly = Choice::new(track_name(Track::Nightly), Track::Nightly.label());
    nightly.disabled = denied.is_some() && current != Track::Nightly;
    let options = vec![
        Choice::new(track_name(Track::Stable), Track::Stable.label()),
        nightly,
    ];
    let picked = track_name(current);
    let select = view.select(
        "update-track",
        &picked,
        options,
        160.,
        theme,
        cx,
        move |this, value, cx| {
            let track = match value == track_name(Track::Nightly) {
                true => Track::Nightly,
                false => Track::Stable,
            };
            if track != current {
                let session = this.host.clone();
                session.update(cx, |_, cx| cx.emit(OpenUpdates(Some(track))));
            }
        },
    );
    let select = match is_locked {
        true => div()
            .opacity(0.64)
            .child(lock::held("update-track-held", select))
            .into_any_element(),
        false => select,
    };
    Some(row.control(select).render(theme))
}
