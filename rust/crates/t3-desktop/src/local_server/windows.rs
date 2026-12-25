//! The windows that say why there is no server: one with what a failing server wrote
//! (`DesktopStartupRecovery.ts`), and the box for a home that is in use.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, ClipboardItem, Context, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, size,
};
use tokio::sync::watch;

use super::home::last_started_version;
use super::{StartFailure, Status};
use crate::VERSION;
use crate::app_update;
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::{Theme, radius};
use crate::ui::{ButtonKind, button};

const RELEASES: &str = "https://github.com/pingdotgg/t3code/releases";

/// Shows the windows as the server's state asks for them, until a server is ready.
pub fn follow(mut status: watch::Receiver<Status>, cx: &mut App) {
    let before = super::home(cx).and_then(|home| last_started_version(&home.state));
    cx.spawn(async move |cx: &mut AsyncApp| {
        let mut shown: Option<AnyWindowHandle> = None;
        let mut started = false;
        loop {
            let now = status.borrow_and_update().clone();
            match now {
                Status::Starting => {}
                Status::Ready(_) => {
                    started = true;
                    if let Some(window) = shown.take() {
                        let _ = window.update(cx, |_, window, _| window.remove_window());
                    }
                }
                // Once it has run, the window with the threads says that it is away.
                Status::Failing(_) if started || shown.is_some() => {}
                Status::Failing(failure) => {
                    cx.update(|cx| {
                        if let Some(updates) = app_update::of(cx) {
                            updates.update(cx, |updates, cx| updates.check(cx).detach());
                        }
                    });
                    let before = before.clone();
                    let logs = cx
                        .update(|cx| super::home(cx).map(|home| home.logs().display().to_string()));
                    let failed = Failed {
                        failure,
                        before: before.filter(|version| version != VERSION),
                        logs: logs.unwrap_or_default(),
                    };
                    shown = open(t("T3 Code could not start"), (640., 480.), failed, cx).await;
                }
                Status::Unavailable(message) => {
                    let main = cx.update(|cx| cx.windows());
                    let title = t("This T3 home is unavailable");
                    let notice = Notice {
                        title: title.into(),
                        message: message.into(),
                    };
                    if open(title, (520., 320.), notice, cx).await.is_some() {
                        for window in main {
                            let _ = window.update(cx, |_, window, _| window.remove_window());
                        }
                    }
                }
            }
            if status.changed().await.is_err() {
                return;
            }
        }
    })
    .detach();
}

async fn open<V: Render + 'static>(
    title: &'static str,
    (width, height): (f32, f32),
    view: V,
    cx: &mut AsyncApp,
) -> Option<AnyWindowHandle> {
    let opened = cx.update(|cx| {
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some(title.into()),
                ..Default::default()
            }),
            app_id: Some(crate::app_id()),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(dp(width), dp(height)),
                cx,
            ))),
            window_min_size: Some(size(dp(420.).min(dp(width)), dp(320.).min(dp(height)))),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |_, cx| {
            cx.new(|cx| {
                if let Some(updates) = app_update::of(cx) {
                    cx.observe(&updates, |_, _, cx| cx.notify()).detach();
                }
                view
            })
        })
    });
    match opened.await {
        Ok((window, _)) => Some(window),
        Err(error) => {
            eprintln!("{title}: {error}");
            None
        }
    }
}

fn page(theme: &Theme) -> gpui_kit::Div {
    crate::assets::base_text(div())
        .flex()
        .flex_col()
        .size_full()
        .gap(dp(14.))
        .p(dp(28.))
        .bg(theme.background)
        .text_color(theme.foreground)
        .font_family(crate::assets::UI_FONT)
        .text_size(dp(13.))
        .line_height(dp(20.))
}

fn heading(text: SharedString) -> gpui_kit::Div {
    div()
        .text_size(dp(18.))
        .line_height(dp(27.))
        .font_weight(FontWeight::BOLD)
        .child(text)
}

enum Offered {
    Page(String),
    Update,
}

struct Failed {
    failure: StartFailure,
    /// The version that last started here, when it is another one.
    before: Option<String>,
    logs: String,
}

impl Failed {
    fn details(&self) -> String {
        format!(
            "T3 Code {VERSION} ({} {}) could not start.\n{}\n\n{}",
            if cfg!(target_os = "macos") {
                "darwin"
            } else {
                std::env::consts::OS
            },
            match std::env::consts::ARCH {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                other => other,
            },
            self.failure.reason,
            self.failure.output
        )
    }

    /// What to do about it, and the button that does it. A newer version comes before the one that
    /// last started here, and that one before the releases page; a version that already failed to
    /// apply would only come back to this window.
    fn offer(&self, cx: &App) -> (String, Option<(String, Offered)>) {
        let updates = app_update::of(cx);
        if let Some(update) = updates.map(|updates| updates.read(cx).state.clone())
            && (update.version.is_none() || update.version != update.not_applied)
        {
            use app_update::Status as Update;
            let version = update.version.as_deref().unwrap_or_default();
            match update.status {
                Update::Downloading => {
                    let percent = (update.percent.unwrap_or_default() / 10.).floor() * 10.;
                    let percent = percent.to_string();
                    return (
                        tr!(
                            "Downloading {version} ({percent}%). T3 Code restarts when the download is done.",
                            version,
                            percent
                        ),
                        None,
                    );
                }
                Update::Available | Update::Downloaded => {
                    return (
                        tr!(
                            "Version {version} is available. It can contain a fix.",
                            version
                        ),
                        Some((tr!("Update to {version}", version), Offered::Update)),
                    );
                }
                Update::Idle | Update::Checking if !self.failure.managed_policy => {
                    return (t("Checking for a newer version…").into(), None);
                }
                _ => {}
            }
        }
        if self.failure.managed_policy {
            return (t("Your organization's managed policy stopped T3 Code from starting. Send the details below to your IT administrator.").into(), None);
        }
        match &self.before {
            Some(version) => (
                tr!(
                    "Version {version} started correctly on this computer. Download it and install it to go back.",
                    version
                ),
                Some((
                    tr!("Download {version}", version),
                    Offered::Page(format!("{RELEASES}/tag/v{version}")),
                )),
            ),
            None => (
                t("Get a different version from the releases page.").into(),
                Some((t("Open releases").into(), Offered::Page(RELEASES.into()))),
            ),
        }
    }
}

impl Render for Failed {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>().clone();
        let (text, action) = self.offer(cx);
        let output = self.failure.output.trim();
        let output: SharedString = if output.is_empty() {
            t("The server wrote no output.").into()
        } else {
            output.to_owned().into()
        };
        let details = self.details();
        page(&theme)
            .child(heading(t("T3 Code could not start").into()))
            .child(self.failure.reason.clone())
            .child(text)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .when_some(action, |row, (label, offered)| {
                        row.child(
                            button("startup-offer", label, ButtonKind::Primary, &theme).on_click(
                                move |_, _, cx| match &offered {
                                    Offered::Page(address) => cx.open_url(address),
                                    Offered::Update => {
                                        if let Some(updates) = app_update::of(cx) {
                                            updates.update(cx, app_update::AppUpdate::update_now);
                                        }
                                    }
                                },
                            ),
                        )
                    })
                    .child(
                        button(
                            "startup-copy",
                            t("Copy details"),
                            ButtonKind::Outline,
                            &theme,
                        )
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(details.clone()));
                        }),
                    )
                    .child(
                        button(
                            "startup-quit",
                            crate::i18n::meaning(0x3637_6190_a4b2_e0fa, "Quit"),
                            ButtonKind::Outline,
                            &theme,
                        )
                        .on_click(|_, _, cx| cx.quit()),
                    ),
            )
            .child(
                div()
                    .id("startup-output")
                    .flex_1()
                    .min_h(dp(60.))
                    .overflow_y_scroll()
                    .p(dp(10.))
                    .rounded(radius())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted)
                    .font_family(crate::assets::MONO_FONT)
                    .text_size(dp(11.))
                    .line_height(dp(15.4))
                    .child(output),
            )
            .child(div().text_color(theme.muted_foreground).child(tr!(
                "Version {version}. T3 Code tries again in the background. Logs: {logDir}",
                version = VERSION,
                logDir = self.logs
            )))
    }
}

/// `dialog.showErrorBox`; the app quits with it.
struct Notice {
    title: SharedString,
    message: SharedString,
}

impl Render for Notice {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>().clone();
        page(&theme)
            .child(heading(self.title.clone()))
            .child(
                div()
                    .id("notice")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(self.message.clone()),
            )
            .child(
                div().flex().justify_end().child(
                    button("notice-ok", t("OK"), ButtonKind::Primary, &theme)
                        .on_click(|_, _, cx| cx.quit()),
                ),
            )
    }
}
