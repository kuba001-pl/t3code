//! The questions before an update of everything and before a change of the update track
//! (`UpdateEverythingDialog.tsx`, `UpdateTrackSwitchDialog.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, Entity, EventEmitter, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled as _, Task, Window, div, px,
};
use serde_json::json;
use t3_client::t3_protocol::shell::{ServerKey, ThreadStatus};

use super::plan::{Place, Release, Row, migration, own_block, update_verb};
use super::{Everything, View, of, providers, run};
use crate::app_update::{self, Action, Status, Track};
use crate::dialog::{self, Dismissed};
use crate::i18n::{around, meaning, t};
use crate::local_server;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::Theme;
use crate::toast::{self, Kind, Toast};
use crate::ui::{fit_middle, icon, text_width};

/// Asks the window for the dialog: about an update, or about the change to a track.
pub struct OpenUpdates(pub Option<Track>);

impl EventEmitter<OpenUpdates> for Session {}

/// `max-w-xl`, and `max-w-lg` while the release is looked up.
const WIDE: f32 = 576.;
const PLAIN: f32 = 512.;
const GAP: f32 = 16.;

/// What the registry says about the newest release of a track (`npmReleaseAtom`).
enum Lookup {
    Running,
    /// The registry has none.
    Nothing,
    Failed(SharedString),
    Found(Release),
}

pub struct UpdatesDialog {
    session: Entity<Session>,
    /// The track the machines change to; otherwise they are updated.
    track: Option<Track>,
    lookup: Lookup,
    /// Machines still look for newer providers, so rows can be added.
    is_checking: bool,
    /// The change of the track has begun and cannot be taken back here.
    is_busy: bool,
    shows_skipped: bool,
    cancel: FocusHandle,
    confirm: FocusHandle,
    scroll: ScrollHandle,
    _work: Vec<Task<()>>,
}

impl EventEmitter<Dismissed> for UpdatesDialog {}

impl UpdatesDialog {
    pub fn new(
        session: Entity<Session>,
        track: Option<Track>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        if let Some(updates) = app_update::of(cx) {
            cx.observe(&updates, |_, _, cx| cx.notify()).detach();
        }
        if let Some(everything) = of(cx).filter(|_| track.is_some()) {
            everything.update(cx, |everything, cx| {
                everything.is_asking = true;
                cx.notify();
            });
            cx.on_release(move |_, cx| {
                everything.update(cx, |everything, cx| {
                    everything.is_asking = false;
                    cx.notify();
                });
            })
            .detach();
        }
        let (cancel, confirm) = (cx.focus_handle(), cx.focus_handle());
        window.focus(&cancel, cx);
        let mut this = Self {
            session,
            track,
            lookup: Lookup::Running,
            is_checking: false,
            is_busy: false,
            shows_skipped: false,
            cancel,
            confirm,
            scroll: ScrollHandle::new(),
            _work: Vec::new(),
        };
        this.look_up(track.unwrap_or_else(Track::own), cx);
        if track.is_none() {
            this.check(cx);
        }
        this
    }

    fn look_up(&mut self, track: Track, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let own = session
            .machines
            .iter()
            .find(|machine| machine.saved.own && machine.saved.enabled);
        let machines: Vec<_> = match own {
            Some(own) => vec![own],
            // Without a server on this computer, any other can ask its registry.
            None => session
                .machines
                .iter()
                .filter(|machine| machine.is_connected())
                .collect(),
        };
        let looks_up = |machine: &&std::rc::Rc<crate::session::Machine>| {
            machine.server_config["environment"]["capabilities"]["npmReleaseLookup"] == true
        };
        let machine = machines
            .iter()
            .find(|machine| looks_up(machine))
            .or(machines.first());
        let problem = match machine {
            None => Some(t("Connect to a server to check releases.")),
            Some(machine) if !machine.server_config["environment"].is_object() => {
                Some(t("Connect to this server to check releases."))
            }
            Some(machine) if !looks_up(machine) => Some(t(
                "This server does not support registry lookups. Update it before switching tracks.",
            )),
            Some(_) => None,
        };
        if let Some(problem) = problem {
            self.lookup = Lookup::Failed(problem.into());
            return;
        }
        let key = machine.map_or(0, |machine| machine.key);
        let answer = session.call_on(key, "server.getNpmRelease", json!({ "spec": track.tag() }));
        self._work.push(cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.lookup = match answer {
                    Ok(release) => match release["version"].as_str() {
                        Some(version) => Lookup::Found(Release {
                            track,
                            version: version.to_owned(),
                            migration: release["databaseMigration"].as_i64(),
                        }),
                        None => Lookup::Nothing,
                    },
                    Err(failure) => Lookup::Failed(match failure.error {
                        Some(_) => failure.message.into(),
                        None => t("Could not check this environment's npm registry. Check the connection and registry settings.").into(),
                    }),
                };
                cx.notify();
            });
        }));
    }

    /// Machines can still remember an older newest version, and so can this app.
    fn check(&mut self, cx: &mut Context<Self>) {
        self.is_checking = true;
        let providers = providers::check(&self.session, true, cx);
        let app = app_update::of(cx).map(|updates| {
            updates.update(cx, |updates, cx| {
                let state = &updates.state;
                match state.action() == Action::None && state.can_check() {
                    true => updates.check(false, cx),
                    false => Task::ready(false),
                }
            })
        });
        self._work.push(cx.spawn(async move |this, cx| {
            providers.await;
            if let Some(app) = app {
                app.await;
            }
            let _ = this.update(cx, |this, cx| {
                this.is_checking = false;
                cx.notify();
            });
        }));
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if !self.is_busy {
            cx.emit(Dismissed);
        }
    }

    /// Whether this app itself changes its track, or stays where it is since its updates are off.
    fn moves_app(track: Track, cx: &gpui_kit::App) -> (bool, bool) {
        let crosses = Track::own() != track;
        let stays = app_update::of(cx).is_some_and(|updates| {
            let state = &updates.read(cx).state;
            // Off only because a policy rules out Nightly, it can still leave it.
            !state.enabled && !(track == Track::Stable && state.blocked_by_policy)
        });
        (crosses && !stays, crosses && stays)
    }

    fn running(&self, keys: &[ServerKey], cx: &gpui_kit::App) -> usize {
        let threads = self.session.read(cx).shell.threads.values();
        threads
            .filter(|thread| {
                keys.contains(&thread.server)
                    && matches!(
                        thread.status,
                        ThreadStatus::Preparing | ThreadStatus::Starting | ThreadStatus::Running
                    )
            })
            .count()
    }

    /// What the dialog shows, as things are now; nothing before the release of a track is known.
    fn view(&self, cx: &gpui_kit::App) -> Option<View> {
        let session = self.session.read(cx);
        let found = match &self.lookup {
            Lookup::Found(release) => Some(release),
            _ => None,
        };
        Some(match self.track {
            Some(track) => View::switch(found?, Self::moves_app(track, cx).0, session),
            None => {
                let newest = found.map(|release| release.version.as_str());
                View::update(newest, session, cx)
            }
        })
    }

    fn confirmed(&mut self, cx: &mut Context<Self>) {
        let (Some(everything), Some(view)) = (of(cx), self.view(cx)) else {
            return;
        };
        let release = match &self.lookup {
            Lookup::Found(release) if self.track.is_some() => release.clone(),
            _ => {
                everything.update(cx, |everything, cx| everything.start(view.plan, cx));
                self.close(cx);
                return;
            }
        };
        self.is_busy = true;
        cx.notify();
        self._work.push(cx.spawn(async move |this, cx| {
            let moves_app = view.plan.app_version.is_some();
            let prepared = prepare(&release, moves_app, cx).await;
            cx.update(|cx| match prepared {
                Ok(downloads_app) => {
                    let mut plan = view.plan;
                    plan.downloads_app = downloads_app;
                    everything.update(cx, |everything: &mut Everything, cx| {
                        everything.start(plan, cx);
                    });
                }
                Err(message) => {
                    let title = tr!("Could not switch to {label}", label = release.track.label());
                    toast::show(Toast::new(Kind::Error, title).description(message), cx);
                }
            });
            let _ = this.update(cx, |this, cx| {
                this.is_busy = false;
                this.close(cx);
            });
        }));
    }
}

/// `prepareLocalTrackSwitch`: saves the track, which is what the user wants also when the app
/// has no build of it yet, and finds one that the database check covers. Whether it still has to
/// be downloaded.
async fn prepare(
    release: &Release,
    moves_app: bool,
    cx: &mut gpui_kit::AsyncApp,
) -> Result<bool, String> {
    let updates = cx.update(|cx| app_update::of(cx));
    let Some(updates) = updates else {
        return Ok(false);
    };
    let least = moves_app.then(|| release.version.clone());
    let saved = cx.update(|cx| {
        updates.update(cx, |updates, cx| {
            updates.change_track(release.track, least, cx)
        })
    });
    saved.await?;
    if !moves_app {
        return Ok(false);
    }
    let state = cx.update(|cx| updates.read(cx).state.clone());
    let version = &release.version;
    match state.version() {
        Some(found) if state.is_offered() && run::is_covered(found, release) => {
            Ok(state.status == Status::Available)
        }
        Some(found) => Err(tr!(
            "This app found {found}, which is older than {version}. Try again in a few minutes.",
            found,
            version
        )),
        None => Err(state
            .message
            .unwrap_or_else(|| tr!("This app found no build of {version} to install.", version))),
    }
}

/// `nothingToMove`: when no machine moves, the answer only saves the track, and where that is
/// saved too it would do nothing. A note, or why the button is locked.
fn nothing_to_move(
    release: &Release,
    view: &View,
    crosses: bool,
    cx: &gpui_kit::App,
) -> (Option<String>, Option<String>) {
    let moves = view.rows.iter().any(|row| row.skipped.is_none());
    if view.plan.app_version.is_some() || moves {
        return (None, None);
    }
    let label = release.track.label();
    let is_everywhere = view.rows.is_empty() && !crosses;
    let saved = app_update::of(cx).map(|updates| updates.read(cx).state.channel);
    if !view.has_updates() && saved == Some(release.track) {
        let reason = match is_everywhere {
            true => tr!("Every connected machine is already on {label}.", label),
            false => tr!("No machine can switch to {label} now.", label),
        };
        return (None, Some(reason));
    }
    let note = match is_everywhere {
        true => tr!(
            "Every connected machine is already on {label}. This only saves the track.",
            label
        ),
        false => tr!(
            "No machine can switch to {label} now. This only saves the track.",
            label
        ),
    };
    (Some(note), None)
}

/// The texts around the rows.
struct Words {
    title: SharedString,
    description: Option<AnyElement>,
    notes: Vec<String>,
    confirm: SharedString,
    locked: Option<String>,
    can_confirm: bool,
}

fn mono(text: SharedString) -> Div {
    div()
        .flex_none()
        // Down to the baseline of the words beside it.
        .relative()
        .top(dp(2.))
        .font(crate::prefs::font(crate::prefs::mono_font()))
        .text_xs()
        .child(text)
}

fn text(size: f32, line: f32) -> Div {
    div().text_size(dp(size)).line_height(dp(line))
}

impl UpdatesDialog {
    fn update_words(&self, view: &View, updating: usize, skipped: usize) -> Words {
        let title = if updating > 0 {
            tr!("Update {count} machines?", count = updating).into()
        } else if self.is_checking {
            t("Checking for updates…").into()
        } else if skipped > 0 {
            t("Nothing to update").into()
        } else {
            t("Up to date").into()
        };
        let providers = super::provider_count(&view.plan);
        let description = (updating > 0).then(|| {
            let mut parts: Vec<AnyElement> = Vec::new();
            let words = |text: String| div().flex_none().child(text).into_any_element();
            if let Some(version) = &view.version {
                if view.plan.app_version.is_some() {
                    parts.push(words("T3 Code\u{a0}".to_owned()));
                    parts.push(mono(version.clone()).into_any_element());
                } else {
                    // Servers move to this app's version, which need not be the newest one.
                    let around = around(tr_pieces!("Servers to {0}", _ = version));
                    let [before, marked, after] = around;
                    parts.push(words(before.replace(' ', "\u{a0}")));
                    parts.push(mono(marked.into()).into_any_element());
                    if !after.is_empty() {
                        parts.push(words(after));
                    }
                }
            }
            let dot = |parts: &mut Vec<AnyElement>| {
                if !parts.is_empty() {
                    parts.push(words("\u{a0}·\u{a0}".to_owned()));
                }
            };
            if providers > 0 {
                dot(&mut parts);
                parts.push(words(tr!("{count} provider updates", count = providers)));
            }
            if self.is_checking {
                dot(&mut parts);
                parts.push(words(t("Checking for more…").to_owned()));
            }
            div()
                .flex()
                .flex_wrap()
                .items_baseline()
                .children(parts)
                .into_any_element()
        });
        Words {
            title,
            description,
            notes: Vec::new(),
            confirm: update_verb().into(),
            locked: None,
            can_confirm: updating > 0,
        }
    }

    fn switch_words(&self, release: &Release, view: &View, cx: &gpui_kit::App) -> Words {
        let label = release.track.label();
        let (moves_app, stays) = Self::moves_app(release.track, cx);
        let (note, idle) = nothing_to_move(release, view, moves_app || stays, cx);
        let mut notes: Vec<String> = note.into_iter().collect();
        if stays {
            let text = t("This app's updates are off here, so reinstall it yourself to switch.");
            notes.push(text.to_owned());
        }
        if moves_app && cfg!(target_os = "macos") {
            let text = t("If T3 Code does not reopen after it restarts, open it again.");
            notes.push(text.to_owned());
        }
        let runs_server = local_server::home(cx).is_none_or(|home| home.settings().local_server);
        let own = runs_server.then(|| {
            let session = self.session.read(cx);
            let own = session.machines.iter().find(|machine| machine.saved.own);
            own.map_or((false, None), |own| {
                (own.is_connected(), migration(&own.server_config))
            })
        });
        let blocked = own_block(release, own).filter(|_| moves_app);
        let locked = blocked.or(idle);
        let description = div()
            .flex()
            .h(dp(21.))
            .items_baseline()
            .child("T3 Code\u{a0}")
            .child(mono(release.version.clone().into()));
        Words {
            title: tr!("Switch to {label}?", label).into(),
            description: Some(description.into_any_element()),
            notes,
            confirm: match self.is_busy {
                true => t("Checking…").into(),
                false => tr!("Switch to {label}", label).into(),
            },
            can_confirm: locked.is_none() && !self.is_busy,
            locked,
        }
    }

    /// `AlertDialogPopup`: only Escape and Cancel close it.
    fn frame(
        &self,
        width: f32,
        title: SharedString,
        description: Option<AnyElement>,
        body: Option<AnyElement>,
        footer: Div,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &cx.global::<Theme>().clone();
        let root = div()
            .id("updates-dialog")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .bg(crate::ui::backdrop(theme))
            .occlude()
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.close(cx);
                }
            }));
        let header = div()
            .flex()
            .flex_none()
            .flex_col()
            .gap_2()
            .p_6()
            .child(
                text(20., 27.5)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(title),
            )
            .children(description.map(|description| {
                text(14., 20.)
                    .text_color(theme.muted_foreground)
                    .child(description)
            }));
        let stops = vec![self.cancel.clone(), self.confirm.clone()];
        dialog::trap_focus(root, stops)
            .child(
                dialog::card(theme)
                    .flex()
                    .flex_col()
                    .max_h_full()
                    .max_w(dp(width))
                    .child(header)
                    .children(body)
                    .child(footer),
            )
            .into_any_element()
    }

    /// The table's columns: names give way first, and a list of providers breaks only between
    /// names.
    fn columns(
        &self,
        rows: &[&Row],
        counts: &[Option<SharedString>],
        window: &Window,
    ) -> [Pixels; 4] {
        let small = dp(12.);
        let normal = dp(14.);
        let widest = |texts: &mut dyn Iterator<Item = (SharedString, Pixels)>| {
            let widths = texts.map(|(text, size)| text_width(&text, size, window).ceil());
            widths.fold(px(0.), Pixels::max)
        };
        let names = rows.iter().map(|row| (row.label.clone(), normal));
        let heading = (SharedString::from(t("Machine")), small);
        let name = widest(&mut names.chain([heading]));
        let name = name.clamp(dp(64.), dp(128.));
        let places = rows
            .iter()
            .filter_map(|row| Some((place_label(row)?, normal)));
        let last = rows.iter().any(|row| row.place == Some(Place::ThisApp));
        let last = last.then(|| (SharedString::from(t("restarts last")), small));
        let place = widest(&mut places.chain(last).chain([("T3 Code".into(), small)]));
        let running = counts.iter().flatten().map(|count| (count.clone(), normal));
        let running = widest(&mut running.into_iter());
        let words = rows.iter().flat_map(|row| &row.providers);
        let words = words.map(|word| (SharedString::from(word.clone()), normal));
        let least = widest(&mut words.chain([(t("Providers").into(), small)]));
        let room = (window.viewport_size().width - dp(32.)).min(dp(WIDE)) - dp(48.) - px(2.);
        let gaps = dp(GAP) * 3.;
        let left = room - gaps - place - running;
        let name = name.min((left - least).max(dp(64.)));
        [name, place, (left - name).max(least), running]
    }

    fn table(
        &self,
        rows: &[&Row],
        view: &View,
        window: &Window,
        theme: &Theme,
        cx: &gpui_kit::App,
    ) -> Div {
        let count = |row: &&Row| {
            let key = row.key?;
            view.restarts.iter().find(|one| one.key == key)?;
            let count = self.running(&[key], cx);
            (count > 0).then(|| SharedString::from(tr!("{count} running", count)))
        };
        let counts: Vec<Option<SharedString>> = rows.iter().map(count).collect();
        let [name, place, providers, running] = self.columns(rows, &counts, window);
        let line = |cells: [Div; 4]| {
            let [first, second, third, fourth] = cells;
            div()
                .flex()
                .gap(dp(GAP))
                .child(first.flex_none().w(name))
                .child(second.flex_none().w(place))
                .child(third.flex_none().w(providers))
                .child(fourth.flex_none().w(running).text_right())
        };
        let heading = line([
            div().child(t("Machine")),
            div().child("T3 Code"),
            div().child(t("Providers")),
            div(),
        ]);
        let last = rows.len().saturating_sub(1);
        let lines = rows
            .iter()
            .zip(counts)
            .enumerate()
            .map(|(at, (row, count))| {
                let label = fit_middle(&row.label, name, dp(14.), window);
                let skipped = row.place.is_none();
                let places = div()
                    .children(place_label(row).map(|label| {
                        div()
                            .when(skipped, |cell| cell.text_color(theme.muted_foreground))
                            .child(label)
                    }))
                    .when(row.place == Some(Place::ThisApp), |cell| {
                        cell.child(
                            text(12., 16.)
                                .text_color(theme.muted_foreground)
                                .child(t("restarts last")),
                        )
                    });
                let end = row.providers.len().saturating_sub(1);
                let names = row.providers.iter().enumerate().map(|(at, name)| {
                    let comma = if at < end { "," } else { "" };
                    div().flex_none().child(format!("{name}{comma}"))
                });
                line([
                    div().whitespace_nowrap().child(label),
                    places,
                    div().flex().flex_wrap().gap_x(dp(4.)).children(names),
                    div()
                        .whitespace_nowrap()
                        .text_color(theme.warning)
                        .children(count),
                ])
                .py(dp(6.))
                .when(at < last, |line| {
                    line.border_b_1()
                        .border_color(crate::settings::widgets::fade(theme.border, 0.5))
                })
            });
        text(14., 20.)
            .flex()
            .flex_col()
            .text_color(theme.foreground)
            .child(
                heading
                    .pb(dp(6.))
                    .border_b_1()
                    .border_color(theme.border)
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground),
            )
            .children(lines)
    }

    fn skipped(
        &self,
        rows: &[&Row],
        window: &Window,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let lit = theme.foreground;
        let chevron = match self.shows_skipped {
            true => "chevron-down",
            false => "chevron-right",
        };
        let trigger = div()
            .id("updates-skipped")
            .flex()
            .items_center()
            .self_start()
            .gap_1()
            .cursor_pointer()
            .hover(move |style| style.text_color(lit))
            .child(icon(chevron, dp(14.), theme.muted_foreground))
            .child(tr!("{count} skipped", count = rows.len()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.shows_skipped = !this.shows_skipped;
                cx.notify();
            }));
        let small = dp(12.);
        let widths = rows
            .iter()
            .map(|row| text_width(&row.label, small, window).ceil());
        let name = widths.fold(px(0.), Pixels::max).min(dp(128.));
        let lines = rows.iter().map(|row| {
            div()
                .flex()
                .gap(dp(12.))
                .child(
                    div()
                        .flex_none()
                        .w(name)
                        .whitespace_nowrap()
                        .child(fit_middle(&row.label, name, small, window)),
                )
                .child(div().flex_1().min_w_0().children(row.skipped.clone()))
        });
        text(12., 16.)
            .flex()
            .flex_col()
            .text_color(theme.muted_foreground)
            .child(trigger)
            .when(self.shows_skipped, |list| {
                list.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(dp(2.))
                        .pt(dp(6.))
                        .pl(dp(18.))
                        .children(lines),
                )
            })
    }

    /// What happens to the threads that run.
    fn interrupted(&self, view: &View, cx: &gpui_kit::App) -> Option<String> {
        let keys = |continues: bool| -> Vec<ServerKey> {
            let restarts = view.restarts.iter();
            let alike = restarts.filter(|one| one.continues_threads == continues);
            alike.map(|one| one.key).collect()
        };
        let stopped = self.running(&keys(false), cx);
        let continuing = self.running(&keys(true), cx);
        let count = stopped + continuing;
        let interrupted = || tr!("{count} running threads will be interrupted.", count);
        match (stopped, continuing) {
            (0, 0) => None,
            (0, _) => Some(tr!(
                "{count} running threads will be interrupted and can resume after the restart.",
                count
            )),
            (_, 0) => Some(interrupted()),
            _ => {
                let resume = tr!("{count} can resume after the restart.", count = continuing);
                Some(format!("{} {resume}", interrupted()))
            }
        }
    }

    fn lookup_dialog(&self, track: Track, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let label = track.label();
        let description = match &self.lookup {
            Lookup::Failed(message) => message.clone(),
            Lookup::Nothing => tr!(
                "Could not find the latest {label} release in this environment's npm registry.",
                label
            )
            .into(),
            _ => t("Checking releases…").into(),
        };
        let [before, marked, after] = around(tr_pieces!("Switch to {0}", _ = label));
        let title = format!("{before}{marked}{after}").into();
        let cancel = dialog::cancel_button(false, &self.cancel, theme)
            .on_click(cx.listener(|this, _, _, cx| this.close(cx)));
        let footer = dialog::footer(theme).child(cancel);
        let description = Some(div().child(description).into_any_element());
        self.frame(PLAIN, title, description, None, footer, cx)
    }
}

/// What stands under "T3 Code": where it is updated, or that it is not.
fn place_label(row: &Row) -> Option<SharedString> {
    let skipped = || {
        let skipped = row.skipped.is_some();
        skipped.then(|| meaning(0xf4ba_f8de_afbb_227d, "Skipped"))
    };
    row.place.map(Place::label).or_else(skipped).map(Into::into)
}

impl Render for UpdatesDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::ui::theme(cx).clone();
        let theme = &theme;
        let Some(view) = self.view(cx) else {
            let track = self.track.unwrap_or_else(Track::own);
            return self.lookup_dialog(track, theme, cx);
        };
        let updates = |row: &&Row| row.place.is_some() || !row.providers.is_empty();
        let updating: Vec<&Row> = view.rows.iter().filter(updates).collect();
        let skipped: Vec<&Row> = view
            .rows
            .iter()
            .filter(|row| row.skipped.is_some())
            .collect();
        let words = match (self.track, &self.lookup) {
            (Some(_), Lookup::Found(release)) => self.switch_words(release, &view, cx),
            _ => self.update_words(&view, updating.len(), skipped.len()),
        };
        let has_body = !(words.notes.is_empty() && updating.is_empty() && skipped.is_empty());
        let body = has_body.then(|| {
            let notes = words.notes.iter().map(|note| {
                text(14., 20.)
                    .text_color(theme.muted_foreground)
                    .child(note.clone())
            });
            let table =
                (!updating.is_empty()).then(|| self.table(&updating, &view, window, theme, cx));
            let skipped = (!skipped.is_empty()).then(|| self.skipped(&skipped, window, theme, cx));
            div()
                .group("updates-body")
                .relative()
                .flex()
                .flex_col()
                .min_h_0()
                .child(
                    div()
                        .id("updates-body")
                        .flex()
                        .flex_col()
                        .gap_3()
                        .min_h_0()
                        .px_6()
                        .pb_4()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .children(notes)
                        .children(table)
                        .children(skipped),
                )
                .child(crate::ui::scroll_fades(&self.scroll, 24., theme.background))
                .child(crate::ui::scrollbar(&self.scroll, "updates-body", theme))
                .into_any_element()
        });
        let line = match words.locked.clone() {
            Some(reason) => Some((reason, theme.foreground)),
            None => self
                .interrupted(&view, cx)
                .map(|text| (text, theme.muted_foreground)),
        };
        let cancel = dialog::cancel_button(false, &self.cancel, theme)
            .when(self.is_busy, |button| button.opacity(0.64).cursor_default())
            .on_click(cx.listener(|this, _, _, cx| this.close(cx)));
        let confirm = dialog::submit_button(
            false,
            words.confirm.clone(),
            !words.can_confirm,
            &self.confirm,
            theme,
        );
        let confirm = confirm.when(words.can_confirm, |button| {
            button.on_click(cx.listener(|this, _, _, cx| this.confirmed(cx)))
        });
        let footer = dialog::footer(theme)
            .children(line.map(|(line, ink)| {
                text(14., 20.)
                    .flex_1()
                    .min_w_0()
                    .text_color(ink)
                    .child(line)
            }))
            .child(cancel)
            .child(confirm);
        let title = words.title.clone();
        self.frame(WIDE, title, words.description, body, footer, cx)
    }
}
