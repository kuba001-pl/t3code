//! `server.reportClientActivity`: tells the server this client is in the foreground, so its
//! background-work gates (provider status refreshes and other opportunistic work) treat the
//! desktop like a web tab. A port of `apps/web/src/lib/backgroundActivityReporter.ts`:
//!
//! - A report goes out 250 ms after the last trigger: connecting (or reconnecting), window
//!   focus or blur, visibility changes, the first interaction after two quiet minutes, and every
//!   75 s while connected.
//! - The lease lasts 120 s. An unchanged report within 15 s of the last one is skipped.
//! - A failed report is retried once after 2 s while the window is visible; a report times out
//!   after 15 s so it can't hold up the next.
//!
//! The desktop subscribes to no `vcs-status` or diagnostics streams yet, so its scopes are the
//! web's baseline: provider status.

use std::time::{Duration, Instant};

use gpui_kit::{Context, Entity, Subscription, Task, Window};
use serde_json::{Value, json};

use crate::session::{Connection, Session};

const REPORT_INTERVAL: Duration = Duration::from_secs(75);
const REPORT_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const DEBOUNCE: Duration = Duration::from_millis(250);
const LEASE_TTL_MS: i64 = 120_000;
const UNCHANGED_SKIP_WINDOW: Duration = Duration::from_secs(15);
const RECENT_INTERACTION_WINDOW_MS: i64 = LEASE_TTL_MS;

pub struct Activity {
    session: Entity<Session>,
    client_id: String,
    visible: bool,
    focused: bool,
    last_interaction_ms: i64,
    /// Bumped on every (re)connect: a new socket is a new server-side session to lease.
    generation: u64,
    connected: bool,
    /// The last report the server accepted: its fingerprint, generation and when it went out.
    last_sent: Option<(String, u64, Instant)>,
    /// The newest report on the wire: attempt number, fingerprint, generation.
    in_flight: Option<(u64, String, u64)>,
    latest_attempt: u64,
    latest_fingerprint: Option<(String, u64)>,
    debounce: Option<Task<()>>,
    retry: Option<Task<()>>,
    report: Option<Task<()>>,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Activity {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![
            cx.observe(&session, |this: &mut Self, session, cx| {
                let session = session.read(cx);
                let connected =
                    session.client().is_some() && session.connection == Connection::Connected;
                if connected != this.connected {
                    this.connected = connected;
                    if connected {
                        this.generation += 1;
                        this.last_sent = None;
                        this.retry = None;
                        this.request(cx);
                    } else {
                        this.last_sent = None;
                        this.in_flight = None;
                        this.retry = None;
                    }
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                this.focused = window.is_window_active();
                this.request(cx);
            }),
            cx.observe_window_visibility(window, |this, _, window, cx| {
                this.visible = window.is_visible();
                if !this.visible {
                    this.retry = None;
                }
                this.request(cx);
            }),
        ];
        let interval = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REPORT_INTERVAL).await;
                if this.update(cx, |this, cx| this.request(cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            session,
            client_id: crate::credentials::activity_client_id(),
            visible: window.is_visible(),
            focused: window.is_window_active(),
            last_interaction_ms: crate::time::now_ms(),
            generation: 0,
            connected: false,
            last_sent: None,
            in_flight: None,
            latest_attempt: 0,
            latest_fingerprint: None,
            debounce: None,
            retry: None,
            report: None,
            _tasks: vec![interval],
            _subscriptions: subscriptions,
        }
    }

    /// Pointer moves, keys, wheel and touch: a report goes out when this ends a quiet spell.
    pub fn record_interaction(&mut self, cx: &mut Context<Self>) {
        let now = crate::time::now_ms();
        let was_recent = recently(self.last_interaction_ms, now);
        self.last_interaction_ms = now;
        if !was_recent {
            self.request(cx);
        }
    }

    /// The last accepted report, for the automation driver.
    #[cfg(automation)]
    pub fn describe(&self) -> String {
        format!(
            "generation={} attempts={} accepted={:?} in_flight={}",
            self.generation,
            self.latest_attempt,
            self.last_sent
                .as_ref()
                .map(|(fingerprint, _, at)| (fingerprint, at.elapsed().as_secs())),
            self.in_flight.is_some()
        )
    }

    fn request(&mut self, cx: &mut Context<Self>) {
        self.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.send(false, cx));
        }));
    }

    fn send(&mut self, is_retry: bool, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let Some(client) = session.client().cloned() else {
            return;
        };
        if session.connection != Connection::Connected {
            return;
        }
        let Some(environment_id) = session.environment_id.clone() else {
            return;
        };
        if is_retry && !self.visible {
            return;
        }
        let observed_ms = crate::time::now_ms();
        let mut payload = json!({
            "environmentId": environment_id,
            "clientId": self.client_id,
            "clientKind": "desktop-renderer",
            "visible": self.visible,
            "focused": self.focused,
            "recentlyInteracted": recently(self.last_interaction_ms, observed_ms),
            "appState": if self.visible { "active" } else { "background" },
            "scopes": [{ "type": "provider-status" }],
            "ttlMs": LEASE_TTL_MS,
        });
        let fingerprint = payload.to_string();
        payload["observedAt"] = Value::from(crate::time::iso_from_ms(observed_ms));
        let generation = self.generation;
        if let Some((sent, sent_generation, at)) = &self.last_sent
            && *sent == fingerprint
            && *sent_generation == generation
            && at.elapsed() < UNCHANGED_SKIP_WINDOW
        {
            return;
        }
        if let Some((_, in_flight, in_flight_generation)) = &self.in_flight
            && *in_flight == fingerprint
            && *in_flight_generation == generation
        {
            return;
        }
        self.retry = None;
        self.latest_attempt += 1;
        let attempt = self.latest_attempt;
        self.latest_fingerprint = Some((fingerprint.clone(), generation));
        // A new report on the wire invalidates the last accepted one, so a failed or superseded
        // attempt can't suppress a quick state restore.
        self.last_sent = None;
        self.in_flight = Some((attempt, fingerprint.clone(), generation));
        let started = Instant::now();
        self.report = Some(cx.spawn(async move |this, cx| {
            let call = std::pin::pin!(client.call::<Value>("server.reportClientActivity", payload));
            let timeout = std::pin::pin!(cx.background_executor().timer(REPORT_TIMEOUT));
            let ok = matches!(
                futures_util::future::select(call, timeout).await,
                futures_util::future::Either::Left((Ok(_), _))
            );
            let _ = this.update(cx, |this, cx| {
                this.settled(attempt, &fingerprint, generation, started, ok, is_retry, cx);
            });
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn settled(
        &mut self,
        attempt: u64,
        fingerprint: &str,
        generation: u64,
        started: Instant,
        ok: bool,
        is_retry: bool,
        cx: &mut Context<Self>,
    ) {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|(at, _, _)| *at == attempt)
        {
            self.in_flight = None;
        }
        if attempt != self.latest_attempt {
            // A superseded report with other state may have landed last; re-assert once.
            if self.latest_fingerprint.as_ref() != Some(&(fingerprint.to_owned(), generation)) {
                self.request(cx);
            }
            return;
        }
        if !ok {
            self.last_sent = None;
            if !is_retry && self.visible {
                self.retry = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(RETRY_DELAY).await;
                    let _ = this.update(cx, |this, cx| this.send(true, cx));
                }));
            }
            return;
        }
        self.retry = None;
        if generation == self.generation {
            self.last_sent = Some((fingerprint.to_owned(), generation, started));
        }
    }
}

fn recently(last_interaction_ms: i64, observed_ms: i64) -> bool {
    last_interaction_ms <= observed_ms
        && observed_ms - last_interaction_ms <= RECENT_INTERACTION_WINDOW_MS
}
