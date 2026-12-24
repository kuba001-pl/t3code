//! "Publish repository" (`PublishRepositoryDialog` in `GitActionsControl.tsx`): the host, the
//! repository to create there, and the result.

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle,
    Focusable as _, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use serde_json::{Value, json};

use super::script_editor::input_box;
use crate::dialog::{self, Dismissed};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{Session, request};
use crate::settings::pages::source_control::option;
use crate::settings::pages::wizard;
use crate::settings::widgets;
use crate::theme::{Theme, radius};
use crate::ui::{Tipped, host_mark, icon, theme};

/// A host a repository can be created on (`sourceControlClients.definitions`).
struct Host {
    kind: &'static str,
    label: &'static str,
    /// `None`: the server the account is signed in to.
    domain: Option<&'static str>,
    path: &'static str,
}

const HOSTS: [Host; 8] = [
    host("github", "GitHub", Some("github.com"), "owner/repo"),
    host("gitlab", "GitLab", Some("gitlab.com"), "group/project"),
    host(
        "cursor-origin",
        "Cursor Origin",
        Some("origin.cursor.com"),
        "owner/repo",
    ),
    host("gitcafe", "GitCafe", Some("git.cafe"), "owner/repo"),
    host(
        "tanstack-source",
        "TanStack Source",
        Some("source.tanstack.com"),
        "owner/repo",
    ),
    host("forgejo", "Forgejo / Gitea", None, "owner/repo"),
    host(
        "bitbucket",
        "Bitbucket",
        Some("bitbucket.org"),
        "workspace/repository",
    ),
    host(
        "azure-devops",
        "Azure DevOps",
        Some("dev.azure.com"),
        "project/repository",
    ),
];

const fn host(
    kind: &'static str,
    label: &'static str,
    domain: Option<&'static str>,
    path: &'static str,
) -> Host {
    Host {
        kind,
        label,
        domain,
        path,
    }
}

fn host_of(kind: &str) -> &'static Host {
    HOSTS
        .iter()
        .find(|host| host.kind == kind)
        .unwrap_or(&HOSTS[0])
}

const STEPS: [&str; 3] = ["Provider", "Repository", "Summary"];

pub struct PublishDialog {
    session: Entity<Session>,
    folder: String,
    /// `server.discoverSourceControl`'s providers.
    providers: Vec<Value>,
    step: usize,
    picked: Option<&'static str>,
    repository: Entity<InputState>,
    remote: Entity<InputState>,
    public: bool,
    https: bool,
    advanced: bool,
    publishing: bool,
    error: Option<String>,
    result: Option<Value>,
    /// Cancel or Back, and Next, Publish or Done.
    stops: [FocusHandle; 2],
    _events: Vec<Subscription>,
}

impl EventEmitter<Dismissed> for PublishDialog {}

impl PublishDialog {
    pub fn new(
        session: Entity<Session>,
        folder: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let repository = cx.new(|cx| InputState::new(window, cx).placeholder("owner/repo"));
        let remote = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("origin")
                .default_value("origin")
        });
        let events = vec![
            cx.subscribe(&repository, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.publish(cx);
                }
                cx.notify();
            }),
        ];
        let stops = [cx.focus_handle(), cx.focus_handle()];
        window.focus(&stops[0], cx);
        let method = "server.discoverSourceControl";
        request(
            &session,
            method,
            json!({}),
            cx,
            |this: &mut Self, result, cx| {
                match result {
                    Ok(found) => {
                        let list = found["sourceControlProviders"].as_array();
                        this.providers = list.cloned().unwrap_or_default();
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            },
        );
        Self {
            session,
            folder,
            providers: Vec::new(),
            step: 0,
            picked: None,
            repository,
            remote,
            public: false,
            https: false,
            advanced: false,
            publishing: false,
            error: None,
            result: None,
            stops,
            _events: events,
        }
    }

    fn found(&self, kind: &str) -> Option<&Value> {
        self.providers.iter().find(|found| found["kind"] == kind)
    }

    /// Why a host can't be used yet (`getPublishProviderReadiness`).
    fn blocked(&self, kind: &str) -> Option<String> {
        let Some(found) = self.found(kind) else {
            return Some(
                t("Provider status unavailable. Open Settings -> Source control & issues and rescan.")
                    .into(),
            );
        };
        if found["status"] != "available" {
            return Some(found["installHint"].as_str().unwrap_or_default().to_owned());
        }
        if found["auth"]["status"] == "unauthenticated" {
            let detail = option(&found["auth"]["detail"]).map(str::to_owned);
            return Some(detail.unwrap_or_else(|| {
                let label = found["label"].as_str().unwrap_or_default();
                tr!("{provider} is not authenticated. Open Settings -> Source control & issues for setup guidance.", provider = label)
            }));
        }
        None
    }

    /// The hosts the settings offer, usable ones first.
    fn hosts(&self, cx: &App) -> Vec<(&'static Host, Option<String>)> {
        let offered = &self.session.read(cx).server_settings["offeredSourceControlProviders"];
        let mut hosts: Vec<_> = HOSTS
            .iter()
            .filter(|host| {
                offered[host.kind]
                    .as_bool()
                    .unwrap_or(host.kind == "github")
            })
            .map(|host| (host, self.blocked(host.kind)))
            .collect();
        hosts.sort_by_key(|(host, blocked)| (blocked.is_some(), host.label.to_lowercase()));
        hosts
    }

    /// The host to publish to, once one is usable.
    fn host(&self, cx: &App) -> Option<&'static Host> {
        let hosts = self.hosts(cx);
        let mut ready = hosts.iter().filter(|(_, blocked)| blocked.is_none());
        let first = ready.clone().next();
        ready
            .find(|(host, _)| Some(host.kind) == self.picked)
            .or(first)
            .map(|(host, _)| *host)
    }

    fn ready(&self, cx: &App) -> bool {
        let typed = self.repository.read(cx).value();
        let owned = typed.trim().split_once('/');
        !self.publishing
            && self.host(cx).is_some()
            && owned
                .is_some_and(|(owner, name)| !owner.trim().is_empty() && !name.trim().is_empty())
    }

    fn next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.host(cx) else {
            return;
        };
        self.step = 1;
        let account = self
            .found(host.kind)
            .and_then(|found| option(&found["auth"]["account"]));
        let prefix = account
            .map(|account| format!("{account}/"))
            .unwrap_or_default();
        self.repository.update(cx, |input, cx| {
            input.set_placeholder(host.path, window, cx);
            if input.value().is_empty() {
                input.set_value(prefix, window, cx);
            }
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn publish(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.host(cx).filter(|_| self.ready(cx)) else {
            return;
        };
        let remote = self.remote.read(cx).value().trim().to_owned();
        let input = json!({
            "cwd": self.folder,
            "provider": host.kind,
            "repository": self.repository.read(cx).value().trim(),
            "visibility": if self.public { "public" } else { "private" },
            "remoteName": if remote.is_empty() { "origin" } else { remote.as_str() },
            "protocol": if self.https { "https" } else { "ssh" },
        });
        self.publishing = true;
        self.error = None;
        cx.notify();
        let method = "sourceControl.publishRepository";
        request(
            &self.session,
            method,
            input,
            cx,
            |this: &mut Self, result, cx| {
                let input = json!({"cwd": this.folder, "omitResult": true});
                request(&this.session, "vcs.refreshStatus", input, cx, |_, _, _| {});
                this.publishing = false;
                match result {
                    Ok(result) => {
                        this.result = Some(result);
                        this.step = 2;
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            },
        );
    }

    fn provider_step(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let current = self.host(cx).map(|host| host.kind);
        let cards: Vec<AnyElement> = self
            .hosts(cx)
            .into_iter()
            .map(|(host, blocked)| {
                let picked = current == Some(host.kind);
                let ink = if blocked.is_some() {
                    theme.muted_foreground
                } else {
                    theme.foreground
                };
                let card = choice(host.kind, picked, blocked.is_none(), theme)
                    .py(dp(11.))
                    .child(host_mark(host.kind, dp(20.), ink))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(host.label),
                    );
                match blocked {
                    None => card
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.picked = Some(host.kind);
                            cx.notify();
                        }))
                        .into_any_element(),
                    Some(reason) => card
                        .opacity(0.64)
                        .child(
                            div()
                                .id(("publish-setup", host.label.len()))
                                .flex_none()
                                .h(dp(20.))
                                .px(dp(5.))
                                .flex()
                                .items_center()
                                .rounded(dp(4.))
                                .border_1()
                                .border_color(theme.warning.opacity(0.3))
                                .text_size(dp(11.))
                                .line_height(dp(16.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.warning_foreground)
                                .cursor_pointer()
                                .child(t("Setup Required"))
                                .tip(reason)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(Dismissed);
                                    this.session.update(cx, |_, cx| {
                                        cx.emit(crate::session::OpenSettings(
                                            "/settings/source-control",
                                        ));
                                    });
                                })),
                        )
                        .into_any_element(),
                }
            })
            .collect();
        section(t("Provider"), grid(cards), theme).into_any_element()
    }

    fn repository_step(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let host = self.host(cx).unwrap_or(&HOSTS[0]);
        let signed_in = self
            .found(host.kind)
            .and_then(|found| option(&found["auth"]["host"]));
        let domain = host.domain.or(signed_in).unwrap_or("your server");
        let muted = theme.muted_foreground;
        let focused = self.repository.read(cx).focus_handle(cx).is_focused(window);
        let path = div()
            .flex()
            .h(dp(38.))
            .rounded(dp(6.))
            .border_1()
            .border_color(if focused { theme.ring } else { theme.input })
            .bg(theme.background)
            .font_family(crate::prefs::mono_font())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(dp(6.))
                    .px(dp(10.))
                    .border_r_1()
                    .border_color(theme.input)
                    .bg(theme.muted.opacity(0.5))
                    .rounded_l(dp(5.))
                    .text_xs()
                    .text_color(muted)
                    .child(host_mark(host.kind, dp(14.), muted))
                    .child(format!("{domain}/")),
            )
            .child(
                div().flex().flex_1().min_w_0().items_center().child(
                    Input::new(&self.repository)
                        .appearance(false)
                        .small()
                        .text_sm()
                        .disabled(self.publishing),
                ),
            );
        let card = |public: bool, glyph, label, detail, cx: &mut Context<Self>| {
            choice(label, self.public == public, true, theme)
                .py(dp(9.))
                .child(icon(glyph, dp(16.), muted))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(div().font_weight(FontWeight::MEDIUM).child(label))
                        .child(
                            div()
                                .text_xs()
                                .line_height(dp(16.))
                                .text_color(muted)
                                .child(detail),
                        ),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.publishing {
                        this.public = public;
                        cx.notify();
                    }
                }))
                .into_any_element()
        };
        let cards = vec![
            card(false, "lock", t("Private"), t("Only invited people"), cx),
            card(true, "globe", t("Public"), t("Anyone on the web"), cx),
        ];
        let ink = theme.foreground;
        let advanced = div()
            .child(
                div().flex().child(
                    div()
                        .id("publish-advanced")
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .line_height(dp(16.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(muted)
                        .cursor_pointer()
                        .hover(move |style| style.text_color(ink))
                        .child(icon(
                            if self.advanced {
                                "chevron-down"
                            } else {
                                "chevron-right"
                            },
                            dp(14.),
                            muted,
                        ))
                        .child(crate::i18n::meaning(0x18c4_c0ec_6803_e392, "Advanced"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.advanced = !this.advanced;
                            cx.notify();
                        })),
                ),
            )
            .when(self.advanced, |section| {
                let protocol = |https: bool, label: &'static str, cx: &mut Context<Self>| {
                    let on = self.https == https;
                    let accent = theme.accent;
                    div()
                        .id(label)
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(dp(32.))
                        .min_w(dp(32.))
                        .px(dp(9.))
                        .rounded(radius())
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if on { theme.foreground } else { muted })
                        .when(on, |toggle| toggle.bg(accent))
                        .hover(move |style| style.bg(accent))
                        .cursor_pointer()
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.https = https;
                            cx.notify();
                        }))
                };
                section.child(
                    div()
                        .mt_3()
                        .flex()
                        .gap_3()
                        .child(
                            self::section(
                                crate::i18n::meaning(0x3c6d_1cae_f66f_3135, "Remote"),
                                div()
                                    .flex()
                                    .child(input_box(&self.remote, window, theme, cx)),
                                theme,
                            )
                            .flex_1()
                            .min_w_0(),
                        )
                        .child(
                            self::section(
                                t("Protocol"),
                                div()
                                    .flex()
                                    .gap(dp(2.))
                                    .child(protocol(false, "SSH", cx))
                                    .child(protocol(true, "HTTPS", cx)),
                                theme,
                            )
                            .flex_1()
                            .min_w_0(),
                        ),
                )
            });
        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(section(t("Repository"), path, theme))
            .child(section(t("Visibility"), grid(cards), theme))
            .child(advanced)
            .when(self.publishing, |step| {
                step.child(
                    well(theme)
                        .text_xs()
                        .text_color(muted)
                        .child(icon("loader-circle", dp(16.), muted))
                        .child(tr!("Publishing repository to {}...", _ = host.label)),
                )
            })
            .children(
                self.error
                    .clone()
                    .filter(|_| !self.publishing)
                    .map(|error| {
                        let red = theme.destructive;
                        div()
                            .px_3()
                            .py_2()
                            .rounded(dp(6.))
                            .border_1()
                            .border_color(red.opacity(0.4))
                            .bg(red.opacity(0.1))
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(red)
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(t("Publish failed")),
                            )
                            .child(div().mt(dp(2.)).child(error))
                    }),
            )
            .into_any_element()
    }

    fn summary_step(&self, theme: &Theme) -> AnyElement {
        let Some(result) = &self.result else {
            return div().into_any_element();
        };
        let repository = &result["repository"];
        let kind = repository["provider"].as_str().unwrap_or_default();
        let host = host_of(kind);
        let pushed = result["status"] == "pushed";
        let text = |key: &str| result[key].as_str().unwrap_or_default();
        let detail = if pushed {
            tr!(
                "{branch} is now live on {provider}.",
                branch = text("branch"),
                provider = host.label
            )
        } else {
            tr!(
                "Remote \"{remote}\" is set up. Make a commit and push it to share your code.",
                remote = text("remoteName")
            )
        };
        let url = repository["url"].as_str().unwrap_or_default().to_owned();
        let green = theme.success_foreground;
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(dp(32.))
                            .rounded_full()
                            .bg(green.opacity(0.15))
                            .child(icon("check", dp(16.), green)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(if pushed {
                                t("Repository published")
                            } else {
                                t("Repository created")
                            }),
                    )
                    .child(
                        div()
                            .max_w(dp(320.))
                            .text_xs()
                            .line_height(dp(16.))
                            .text_center()
                            .text_color(theme.muted_foreground)
                            .child(detail),
                    ),
            )
            .child(
                well(theme)
                    .child(host_mark(host.kind, dp(14.), theme.muted_foreground))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(crate::prefs::mono_font())
                            .text_xs()
                            .text_color(theme.foreground)
                            .child(
                                repository["nameWithOwner"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned(),
                            ),
                    ),
            )
            .child(
                widgets::outline_button(
                    "publish-open",
                    None,
                    tr!("Open on {}", _ = host.label),
                    false,
                    theme,
                )
                .w_full()
                .on_click(move |_, _, cx| cx.open_url(&url)),
            )
            .into_any_element()
    }
}

/// `rounded-lg border bg-muted/40`: a line set into the panel.
fn well(theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .rounded(radius())
        .border_1()
        .map(|well| {
            if theme.is_dark() {
                well.border_color(gpui_kit::transparent_black())
                    .bg(gpui_kit::white().opacity(0.035))
            } else {
                well.border_color(theme.input).bg(theme.muted.opacity(0.4))
            }
        })
}

fn section(label: &'static str, content: impl IntoElement, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(label),
        )
        .child(content)
}

/// Cards two to a row.
fn grid(cards: Vec<AnyElement>) -> Div {
    let mut rows = Vec::new();
    let mut cards = cards.into_iter();
    while let Some(first) = cards.next() {
        let second = cards.next();
        let filler = second.is_none().then(|| div().flex_1());
        rows.push(
            div()
                .flex()
                .gap_3()
                .child(first)
                .children(second)
                .children(filler),
        );
    }
    div().flex().flex_col().gap_3().children(rows)
}

/// `RadioPrimitive.Root` as a card.
fn choice(id: &'static str, picked: bool, enabled: bool, theme: &Theme) -> gpui_kit::Stateful<Div> {
    let clear = gpui_kit::transparent_black();
    let (border, fill, hover) = match (picked, theme.is_dark()) {
        (true, true) => {
            let fill = theme.primary.opacity(0.1);
            (theme.primary.opacity(0.3), fill, fill)
        }
        (true, false) => (theme.primary, theme.background, theme.background),
        (false, true) => (clear, gpui_kit::white().opacity(0.035), theme.accent),
        (false, false) => (theme.border, theme.background, theme.muted.opacity(0.5)),
    };
    div()
        .id(id)
        .flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap_3()
        .px(dp(11.))
        .rounded(radius())
        .border_1()
        .border_color(border)
        .bg(fill)
        .when(picked && !theme.is_dark(), |card| {
            card.shadow(vec![gpui_kit::BoxShadow {
                color: theme.primary.opacity(0.35),
                offset: gpui_kit::point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: dp(3.),
                inset: true,
            }])
        })
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.foreground)
        .when(enabled, |card| {
            card.cursor_pointer().hover(move |style| style.bg(hover))
        })
}

impl Render for PublishDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let content = match self.step {
            0 => self.provider_step(&theme, cx),
            1 => self.repository_step(&theme, window, cx),
            _ => self.summary_step(&theme),
        };
        let back: wizard::OnStep<Self> = std::rc::Rc::new(|this, step, cx| {
            if this.step < 2 && step < this.step && !this.publishing {
                this.step = step;
                cx.notify();
            }
        });
        let label = self.host(cx).map(|host| host.label).unwrap_or_default();
        let provider = if self.step > 0 {
            format!("Provider: {label}")
        } else {
            t("Provider").to_owned()
        };
        let steps = wizard::steps(
            "publish",
            &[provider.as_str(), t(STEPS[1]), t(STEPS[2])],
            self.step,
            Some(back),
            &theme,
            cx,
        );
        let [back, forward] = &self.stops;
        let footer = dialog::bare_footer().map(|footer| {
            if self.step == 2 {
                return footer.child(
                    dialog::submit_button(false, t("Done"), false, forward, &theme)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(Dismissed))),
                );
            }
            let first = self.step == 0;
            let publishing = self.publishing;
            let blocked = if first {
                self.host(cx).is_none()
            } else {
                !self.ready(cx)
            };
            let forward_label = match (first, publishing) {
                (true, _) => crate::i18n::meaning(0x77b5_f98f_1f9a_4ca7, "Next"),
                (_, true) => t("Publishing..."),
                _ => t("Publish"),
            };
            footer
                .child(
                    dialog::outline_button(
                        false,
                        "publish-back",
                        if first { t("Cancel") } else { t("Back") },
                        back,
                        &theme,
                    )
                    .when(publishing, |button| button.opacity(0.64))
                    .when(!publishing, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| {
                            if this.step == 0 {
                                cx.emit(Dismissed);
                            } else {
                                this.step = 0;
                                cx.notify();
                            }
                        }))
                    }),
                )
                .child(
                    dialog::submit_button(false, forward_label, blocked, forward, &theme).when(
                        !blocked,
                        |button| {
                            button.on_click(cx.listener(|this, _, window, cx| {
                                if this.step == 0 {
                                    this.next(window, cx);
                                } else {
                                    this.publish(cx);
                                }
                            }))
                        },
                    ),
                )
        });
        let mut stops = Vec::new();
        if self.step == 1 {
            stops.push(self.repository.read(cx).focus_handle(cx));
            if self.advanced {
                stops.push(self.remote.read(cx).focus_handle(cx));
            }
        }
        if self.step < 2 {
            stops.push(back.clone());
        }
        stops.push(forward.clone());
        let close = cx.entity().downgrade();
        dialog::Frame {
            id: "publish-dialog",
            width: 576.,
            title: t("Publish repository").into(),
            description: Some(
                t("Pick where to host it, then point us at a repo to push to.").into(),
            ),
            header: Some(steps),
            panel: Some(wizard::panel("publish", content, &theme)),
            stops,
            ..Default::default()
        }
        .render(div(), footer, &theme, move |_, cx| {
            let _ = close.update(cx, |_, cx| cx.emit(Dismissed));
        })
    }
}
