//! What is wrong with the agent the open chat uses (`ProviderStatusBanner.tsx`).

use std::collections::HashSet;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::config::{ProviderStatus, ServerProvider};

use crate::alert::{Alert, Tone};
use crate::i18n::t;
use crate::pr_detail::render::{Kind, xs_button};
use crate::session::{OpenProvider, Selection, Session};
use crate::settings::pages::providers::driver_label;
use crate::settings::widgets::ghost_muted_button;
use crate::theme::Theme;
use crate::thread_view::ThreadView;
use crate::ui::{Tipped as _, link};

/// The banners put away, and the agents being looked at again.
#[derive(Default)]
pub struct State {
    dismissed: HashSet<String>,
    refreshing: HashSet<String>,
}

/// `resolveComposerProviderSelection`: the first agent asked for that is on, else the first on.
fn shown<'a>(session: &'a Session, cx: &'a App) -> Option<&'a ServerProvider> {
    let picked = session.picks(cx).and_then(|picks| picks.model.clone());
    let of_thread = match &session.selection {
        Selection::Thread(_) => {
            let detail = session.thread.read(cx).detail.as_ref();
            detail.map(|detail| detail.thread.model_selection.clone())
        }
        Selection::Draft { .. } => session.automatic_model(session.current_project(cx).as_ref()),
        Selection::None => return None,
    };
    let on = || {
        session
            .project_providers(cx)
            .filter(|provider| provider.availability.as_deref() != Some("unavailable"))
    };
    [picked, of_thread]
        .into_iter()
        .flatten()
        .find_map(|model| on().find(|provider| provider.instance_id == model.instance_id))
        .or_else(|| on().next())
}

fn is_signed_out(provider: &ServerProvider) -> bool {
    provider.auth.status == "unauthenticated"
}

/// `getIncompatibleVersion`: whether this version is known to be broken, and what is said of it.
fn incompatible(provider: &ServerProvider) -> Option<(bool, Option<&str>)> {
    if provider.status == ProviderStatus::Error && is_signed_out(provider) {
        return None;
    }
    let advisory = provider.extra.get("compatibilityAdvisory")?;
    let broken = advisory["status"] == "broken";
    let unsupported =
        provider.status == ProviderStatus::Ready && advisory["status"] == "unsupported";
    (broken || unsupported).then(|| (broken, advisory["message"].as_str()))
}

/// `getProviderStatusBannerKey`; nothing to say without one.
fn key(provider: &ServerProvider) -> Option<String> {
    if provider.status == ProviderStatus::Disabled {
        return None;
    }
    if let Some((broken, message)) = incompatible(provider) {
        return Some(format!(
            "{}\0{broken}\0{}\0{}",
            provider.instance_id,
            provider.version.as_deref().unwrap_or_default(),
            message.unwrap_or_default()
        ));
    }
    if provider.status == ProviderStatus::Ready {
        return None;
    }
    // Antigravity validates credentials at session start; unknown restart auth is not failure.
    if provider.driver == "antigravity"
        && provider.installed
        && provider.status == ProviderStatus::Warning
        && provider.auth.status == "unknown"
    {
        return None;
    }
    Some(format!(
        "{}\0{:?}\0{}\0{}",
        provider.instance_id,
        provider.status,
        provider.auth.status,
        provider.message.as_deref().unwrap_or_default()
    ))
}

fn can(provider: &ServerProvider, what: &str) -> bool {
    (provider.extra.get("setup")).is_some_and(|setup| setup[what] == true)
}

fn has_setup(provider: &ServerProvider) -> bool {
    provider.driver == "antigravity"
        || can(provider, "canAuthenticate")
        || can(provider, "canInstall")
}

fn name(provider: &ServerProvider) -> String {
    let name = provider.display_name.as_deref().map(str::trim);
    name.filter(|name| !name.is_empty())
        .map_or_else(|| driver_label(&provider.driver), str::to_owned)
}

/// `getProviderStatusMessage`.
fn message(provider: &ServerProvider) -> String {
    if let Some(text) = &provider.message {
        return text.clone();
    }
    if !provider.installed && has_setup(provider) {
        return tr!(
            "Open provider setup to install {provider} on this environment.",
            provider = driver_label(&provider.driver)
        );
    }
    if is_signed_out(provider) {
        let text = if !has_setup(provider) {
            t("Sign in via the CLI to authenticate again.")
        } else if provider.driver == "antigravity" {
            t("Open provider setup to sign in with Google.")
        } else {
            t("Open provider setup to sign in.")
        };
        return text.to_owned();
    }
    match provider.status {
        ProviderStatus::Ready => t("No models are available for this provider.").to_owned(),
        ProviderStatus::Error => {
            tr!(
                "{provider} provider is unavailable.",
                provider = name(provider)
            )
        }
        _ => tr!(
            "{provider} provider has limited availability.",
            provider = name(provider)
        ),
    }
}

/// What the banner shows, taken from the session once for each change.
#[derive(Clone, PartialEq)]
pub struct Trouble {
    provider: ServerProvider,
    computer: String,
    key: String,
    can_set_up: bool,
    can_refresh: bool,
}

impl Trouble {
    pub fn of(session: &Session, cx: &App) -> Option<Self> {
        let provider = shown(session, cx)?;
        let environment = session.environment_id().unwrap_or_default().to_owned();
        Some(Self {
            key: format!("{environment}\0{}", key(provider)?),
            computer: session.environment_label().to_owned(),
            can_set_up: !session.grants.deny("providers:manage"),
            can_refresh: session.is_connected() && !session.grants.deny("orchestration:read"),
            provider: provider.clone(),
        })
    }
}

impl State {
    pub fn shows(&self, trouble: &Trouble) -> bool {
        !self.dismissed.contains(&trouble.key)
    }

    pub fn draw(
        &self,
        trouble: &Trouble,
        theme: &Theme,
        cx: &Context<ThreadView>,
    ) -> Option<AnyElement> {
        if !self.shows(trouble) {
            return None;
        }
        let provider = &trouble.provider;
        let name = name(provider);
        let set_up = || {
            let instance = provider.instance_id.clone();
            cx.listener(move |this, _, _, cx| {
                let instance = instance.clone();
                this.session()
                    .update(cx, |_, cx| cx.emit(OpenProvider(instance)));
            })
        };
        let dismiss = |label: String| {
            let key = trouble.key.clone();
            ghost_muted_button("provider-status-dismiss", Some("x"), None, 24., theme)
                .aria_label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.troubles.dismissed.insert(key.clone());
                    cx.notify();
                }))
                .into_any_element()
        };
        // `welcomeSetupFor`: installs an agent that never was, or signs in a signed-out one.
        let installs = !provider.installed && can(provider, "canInstall");
        let signs_in =
            provider.installed && is_signed_out(provider) && can(provider, "canAuthenticate");
        let (tone, title, body, dismiss) = if trouble.can_set_up && (installs || signs_in) {
            let computer = trouble.computer.clone();
            let (title, text) = if installs {
                (
                    tr!(
                        "{provider} is not set up on {computer}",
                        provider = name,
                        computer
                    ),
                    t("Install it and sign in. It takes about a minute."),
                )
            } else {
                (
                    tr!(
                        "{provider} is not signed in on {computer}",
                        provider = name,
                        computer
                    ),
                    t("Sign in to use it here."),
                )
            };
            let label = tr!("Set up {provider}", provider = name);
            let body = div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .child(text)
                .child(
                    xs_button(
                        "provider-set-up",
                        None,
                        Some(label.into()),
                        Kind::Primary,
                        theme,
                    )
                    .tab_index(0)
                    .on_click(set_up()),
                );
            let away = dismiss(tr!("Dismiss {provider} setup", provider = name));
            (Tone::Plain, title, body.into_any_element(), away)
        } else {
            self.status(trouble, &name, set_up(), dismiss, theme, cx)
        };
        let card = Alert {
            tone,
            glyph: "info",
            glyph_ink: None,
            title: Some(title.into()),
            body,
            action: Some(dismiss),
            compact: false,
            glass: true,
        };
        Some(card.draw(theme).occlude().into_any_element())
    }

    fn status(
        &self,
        trouble: &Trouble,
        name: &str,
        set_up: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut App) + 'static,
        dismiss: impl Fn(String) -> AnyElement,
        theme: &Theme,
        cx: &Context<ThreadView>,
    ) -> (Tone, String, AnyElement, AnyElement) {
        let provider = &trouble.provider;
        let version = provider.version.clone().unwrap_or_default();
        let advisory = incompatible(provider);
        let title = match advisory {
            _ if provider.status == ProviderStatus::Error && is_signed_out(provider) => {
                tr!("{provider} is unauthenticated", provider = name)
            }
            Some((true, _)) => tr!(
                "{provider} {version} is known to be broken",
                provider = name,
                version
            ),
            Some((false, _)) => tr!(
                "{provider} {version} is unsupported",
                provider = name,
                version
            ),
            None => tr!("{provider} provider status", provider = name),
        };
        let warns = match advisory {
            Some((broken, _)) => !broken,
            None => provider.status == ProviderStatus::Warning,
        };
        let says: SharedString = advisory
            .and_then(|(_, text)| text.map(str::to_owned))
            .unwrap_or_else(|| message(provider))
            .into();
        let key = trouble.key.clone();
        let refreshing = self.refreshing.contains(&key);
        let instance = provider.instance_id.clone();
        let refresh = xs_button(
            "provider-refresh",
            Some("refresh-cw"),
            Some(if refreshing {
                t("Refreshing...").into()
            } else {
                t("Refresh").into()
            }),
            Kind::Outline,
            theme,
        )
        .aria_label(tr!("Refresh {provider} provider status", provider = name))
        .map(|button| {
            if refreshing || !trouble.can_refresh {
                return button.opacity(0.64);
            }
            button
                .tab_index(0)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let (key, view) = (key.clone(), cx.weak_entity());
                    this.troubles.refreshing.insert(key.clone());
                    let input = json!({ "instanceId": instance, "refreshModels": true });
                    this.session().update(cx, |session, cx| {
                        let done =
                            move |_: &mut Session,
                                  _: Result<Value, String>,
                                  cx: &mut Context<Session>| {
                                let _ = view.update(cx, |this, cx| {
                                    this.troubles.refreshing.remove(&key);
                                    cx.notify();
                                });
                            };
                        session.rpc("server.refreshProviders", input, cx, done);
                    });
                    cx.notify();
                }))
        });
        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .id("provider-status-text")
                    .line_clamp(3)
                    .text_ellipsis()
                    .tip(says.clone())
                    .child(says),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap_3()
                    .when(has_setup(provider), |row| {
                        let label = t("Open provider setup");
                        row.child(link("provider-setup", label, false, theme).on_click(set_up))
                    })
                    .child(refresh),
            );
        let away = match provider.status {
            ProviderStatus::Error => tr!("Dismiss {provider} provider error", provider = name),
            ProviderStatus::Warning => tr!("Dismiss {provider} provider warning", provider = name),
            _ => tr!("Dismiss {provider} provider ready", provider = name),
        };
        let tone = if warns { Tone::Warning } else { Tone::Error };
        (tone, title, body.into_any_element(), dismiss(away))
    }
}

/// `mx-auto w-fit max-w-[calc(100%-2rem)] pt-3`: a banner in the lane over the conversation.
pub fn in_lane(card: impl IntoElement) -> AnyElement {
    div()
        .flex()
        .justify_center()
        .px_4()
        .pt_3()
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(fields: Value) -> ServerProvider {
        let mut base = json!({
            "instanceId": "codex", "driver": "codex", "enabled": true, "installed": true,
            "version": "1.2.3", "status": "ready", "auth": { "status": "authenticated" },
            "checkedAt": "2026-12-25T00:00:00.000Z", "models": [],
        });
        for (name, value) in fields.as_object().into_iter().flatten() {
            base[name] = value.clone();
        }
        serde_json::from_value(base).expect("a provider")
    }

    #[test]
    fn speaks_only_of_agents_in_trouble() {
        assert_eq!(key(&provider(json!({}))), None);
        assert_eq!(key(&provider(json!({ "status": "disabled" }))), None);
        let restarted = json!({
            "driver": "antigravity", "status": "warning", "auth": { "status": "unknown" },
        });
        assert_eq!(key(&provider(restarted)), None);
        let broken = json!({ "compatibilityAdvisory": { "status": "broken", "message": "No." } });
        assert_eq!(
            key(&provider(broken)).as_deref(),
            Some("codex\0true\x001.2.3\0No.")
        );
        let signed_out = json!({
            "status": "error", "auth": { "status": "unauthenticated" },
            "compatibilityAdvisory": { "status": "broken", "message": "No." },
        });
        let signed_out = provider(signed_out);
        assert!(key(&signed_out).is_some());
        assert_eq!(incompatible(&signed_out), None);
    }
}
