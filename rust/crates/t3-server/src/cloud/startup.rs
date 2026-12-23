//! What T3 Connect does by itself while a server runs (`server.ts` `layerCloudDesiredLinkReconcile`,
//! `cloud/managedTunnelStartup.ts`, `relay/HeldHooksWaker.ts`): brings the stored link back up,
//! keeps its tunnel registered and leading here, and releases it at the end.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tokio::task::AbortHandle;

use super::config::{self, HOLD_WEBHOOKS, LinkMode};
use super::host_request::{self, Step};
use super::link::Registration;
use super::{Connect, ConnectError, public_config, reachability, sleep_jitter};
use crate::SharedState;
use crate::cli::service::manager::{RESTART_MARKER_FILE, STATE_FILE};

const REGISTRATION_WINDOW: Duration = Duration::from_secs(10 * 60);
const RETRY_BASE: Duration = Duration::from_secs(1);
/// Every managed host shares one relay, so a failing one is not asked more often than this.
const RETRY_MAX: Duration = Duration::from_secs(5 * 60);
const RECOVERY_COOLDOWN: Duration = Duration::from_secs(2 * 60);
const RECOVERY_COOLDOWN_MAX: Duration = Duration::from_secs(30 * 60);
/// A request this long after the cooldown means that the last recovery had worked.
const RECOVERY_SETTLED: Duration = Duration::from_secs(10 * 60);
/// Updates start many hosts at once; this spreads their first calls.
const FIRST_REGISTRATION_JITTER_MS: u32 = 30_000;
const ORIGIN_CHECK_INTERVAL: Duration = Duration::from_secs(60);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(10);
const RESTART_MARKER_TTL: Duration = Duration::from_secs(60);
const STOP_MARKER_FILE: &str = ".service-stopping";
const FAST_POLL: Duration = Duration::from_secs(10);
const SLOW_POLL: Duration = Duration::from_secs(60);
const FAST_POLL_WINDOW: Duration = Duration::from_secs(30 * 60);
/// cloudflared registers several connections at once; they are one reason to wake.
const WAKE_DEBOUNCE: Duration = Duration::from_secs(3);
const WAKE_RETRIES: u32 = 3;

/// `relayRetrySchedule`: 1 s, doubled up to 5 min, or as long as the relay asks for.
#[derive(Default)]
struct RelayRetry {
    attempts: u32,
}

impl RelayRetry {
    fn delay(&mut self, error: &ConnectError) -> Duration {
        let delay = RETRY_BASE.saturating_mul(1 << self.attempts.min(20));
        self.attempts += 1;
        let asked = match error {
            ConnectError::Relay(error) => error.retry_after,
            _ => None,
        };
        sleep_jitter(delay.min(RETRY_MAX))
            .min(RETRY_MAX)
            .max(asked.unwrap_or_default())
    }
}

/// `retryAcrossWindow`: the window closes at the first wait that would end after it.
#[derive(Default)]
struct WindowedRetry {
    retry: RelayRetry,
    started: Option<Instant>,
    past: bool,
}

enum Next {
    GiveUp,
    Wait(Duration),
    /// Wait, but the window has just closed.
    WindowClosed(Duration),
}

impl WindowedRetry {
    fn next(&mut self, error: &ConnectError, inside: bool, past: bool) -> Next {
        if !(if self.past { past } else { inside }) {
            return Next::GiveUp;
        }
        let elapsed = self.started.get_or_insert_with(Instant::now).elapsed();
        let delay = self.retry.delay(error);
        if self.past || elapsed + delay < REGISTRATION_WINDOW {
            return Next::Wait(delay);
        }
        self.past = true;
        if past {
            Next::WindowClosed(delay)
        } else {
            Next::GiveUp
        }
    }
}

/// `nextManagedTunnelRecoveryCooldown`: a recovery only replaces the relay's side, so requests
/// that keep coming have a local reason and wait longer each time.
fn next_cooldown(current: Duration, since_last: Option<Duration>) -> Duration {
    match since_last {
        Some(since) if since < current + RECOVERY_SETTLED => {
            (current * 2).min(RECOVERY_COOLDOWN_MAX)
        }
        _ => RECOVERY_COOLDOWN,
    }
}

fn is_retryable_call(error: &ConnectError) -> bool {
    error.is_retryable() && !error.is_unavailable_endpoint()
}

/// The work of T3 Connect behind a running server.
pub struct Running {
    state: SharedState,
    tasks: Vec<AbortHandle>,
}

/// Starts it all; nothing here holds up the server.
pub async fn start(state: &SharedState) -> Running {
    let connect = &state.connect;
    super::ledger::reap_orphans(&state.config.state_dir).await;
    let mut tasks = Vec::new();
    if connect.is_allowed() {
        let mut spawn = |task: std::pin::Pin<Box<dyn Future<Output = ()> + Send>>| {
            tasks.push(tokio::spawn(task).abort_handle());
        };
        spawn(Box::pin(recover_on_request(state.clone())));
        spawn(Box::pin(watch_origin(state.clone())));
        spawn(Box::pin(restore_link(state.clone())));
        spawn(Box::pin(wake_held_hooks(state.clone())));
    } else {
        match connect.unlink(state).await {
            Ok(_) => eprintln!("T3 Connect is off by managed policy; unlinked."),
            Err(error) => {
                eprintln!("Failed to unlink T3 Connect turned off by managed policy: {error}");
            }
        }
    }
    reachability::start(connect);
    super::awareness::start(state);
    Running {
        state: state.clone(),
        tasks,
    }
}

impl Running {
    /// Gives the tunnel back and ends its relay client.
    pub async fn stop(self) {
        for task in &self.tasks {
            task.abort();
        }
        let connect = &self.state.connect;
        if connect.is_allowed() {
            let base_dir = self.state.config.base_dir.clone();
            let release = connect.release(&self.state, || is_updating(&base_dir));
            match tokio::time::timeout(RELEASE_TIMEOUT, release).await {
                Ok(Ok(true)) => eprintln!("Released the managed tunnel on shutdown"),
                Ok(Ok(false)) => {}
                failed => {
                    let error = match failed {
                        Ok(Err(error)) => error.to_string(),
                        _ => "The relay did not respond in time.".to_owned(),
                    };
                    eprintln!(
                        "Failed to release the managed tunnel on shutdown; the next link reuses it: {error}"
                    );
                }
            }
        }
        connect.runtime.apply(None).await;
    }
}

/// `desktopUpdateRestartPending` and `pendingUpdateHandoffExists`: the server stops for an update
/// and comes straight back.
fn is_updating(base_dir: &Path) -> bool {
    let runtime = base_dir.join("runtime");
    let marker = runtime.join(RESTART_MARKER_FILE);
    if let Ok(written) = std::fs::metadata(&marker).map(|marker| marker.modified()) {
        // It counts for one shutdown only.
        let _ = std::fs::remove_file(&marker);
        let fresh = written.is_ok_and(|written| {
            SystemTime::now()
                .duration_since(written)
                .is_ok_and(|age| age < RESTART_MARKER_TTL)
        });
        if fresh {
            return true;
        }
    }
    let pending = std::fs::read(runtime.join(STATE_FILE))
        .ok()
        .and_then(|state| serde_json::from_slice::<serde_json::Value>(&state).ok())
        .is_some_and(|state| state["update"]["status"] == "pending");
    pending && !runtime.join(STOP_MARKER_FILE).exists()
}

/// Runs one recovery per request, one at a time.
async fn recover_on_request(state: SharedState) {
    let connect = &state.connect;
    let (mut cooldown, mut last) = (RECOVERY_COOLDOWN, None::<Instant>);
    loop {
        let wanted = connect.runtime.recovery_requested().await;
        let since_last = last.map(|last| last.elapsed());
        cooldown = next_cooldown(cooldown, since_last);
        if let Some(since) = since_last {
            tokio::time::sleep(cooldown.saturating_sub(since)).await;
        }
        let mut retry = RelayRetry::default();
        let recovered = loop {
            match connect.recover(&state, &wanted).await {
                Err(error) if is_retryable_call(&error) => {
                    tokio::time::sleep(retry.delay(&error).max(RECOVERY_COOLDOWN)).await;
                }
                other => break other,
            }
        };
        // Measured from the end, or a recovery that waited out an outage would look settled.
        last = Some(Instant::now());
        match recovered {
            Ok(true) => eprintln!("T3 Connect managed tunnel recovered"),
            Ok(false) => {}
            Err(error) => eprintln!("Failed to recover the T3 Connect managed tunnel: {error}"),
        }
    }
}

/// `watchManagedTunnelOrigin`: only this server runs the relay client, so an ingress that names
/// another origin is a dead registration.
async fn watch_origin(state: SharedState) {
    let connect = &state.connect;
    let origin_of = |url: &str| {
        let url = url::Url::parse(url).ok()?;
        Some(url.origin().ascii_serialization())
    };
    let local = origin_of(&connect.origin().http());
    let mut wait = ORIGIN_CHECK_INTERVAL;
    loop {
        tokio::time::sleep(wait).await;
        let connector = connect.runtime.inspect().await;
        let Some(ingress) = connector.and_then(|connector| connector.origin) else {
            continue;
        };
        let ingress = origin_of(&ingress);
        if ingress.is_some() && ingress == local {
            wait = ORIGIN_CHECK_INTERVAL;
            continue;
        }
        eprintln!(
            "T3 Connect routes this server's tunnel to another origin; registering this server \
             again: {}",
            ingress.as_deref().unwrap_or("unparseable")
        );
        if let Err(error) = register_again(&state).await {
            eprintln!("Failed to register this server's T3 Connect origin again: {error}");
        }
        wait = (wait * 2).min(RECOVERY_COOLDOWN_MAX);
    }
}

async fn register_again(state: &SharedState) -> Result<(), ConnectError> {
    let connect = &state.connect;
    // A publish-only link never leads the tunnel to this host.
    if config::desired_link(&connect.secrets)? == Some(LinkMode::PublishOnly) {
        return Ok(());
    }
    if let Registration::RecoveryRequired(config) = connect.register(state, false).await? {
        connect.runtime.request_recovery(config);
    }
    Ok(())
}

async fn start_confirmed(connect: &Connect) -> bool {
    connect.start_if_confirmed().await.unwrap_or_else(|error| {
        eprintln!("Failed to start the confirmed T3 Connect tunnel: {error}");
        false
    })
}

/// Registers the stored tunnel; `None` once that has failed for good.
async fn register(state: &SharedState, started: bool) -> Option<Registration> {
    let connect = &state.connect;
    let mut retry = WindowedRetry::default();
    let registered = loop {
        let error = match connect.register(state, true).await {
            Ok(registration) => break Ok(registration),
            Err(error) => error,
        };
        let again = is_retryable_call(&error);
        match retry.next(&error, again, again) {
            Next::GiveUp => break Err(error),
            Next::Wait(delay) => tokio::time::sleep(delay).await,
            Next::WindowClosed(delay) => {
                // A relay client starts meanwhile only for the origin the relay once confirmed.
                if !started {
                    start_confirmed(connect).await;
                }
                tokio::time::sleep(delay).await;
            }
        }
    };
    match registered {
        Ok(registration) => {
            if matches!(registration, Registration::Ready(_)) {
                eprintln!("T3 Connect managed tunnel recovery registered");
            }
            Some(registration)
        }
        Err(error) => {
            eprintln!("Failed to register T3 Connect managed tunnel recovery: {error}");
            None
        }
    }
}

async fn register_after_link(state: &SharedState, started: bool) {
    if let Some(Registration::RecoveryRequired(config)) = register(state, started).await {
        state.connect.runtime.request_recovery(config);
    }
}

/// Makes the link the command line asked for. A local failure ends it, as every try provisions a
/// tunnel; an unavailable relay does not, as nobody may be there to restart this host.
async fn reconcile(state: &SharedState) -> Option<LinkMode> {
    let mut retry = WindowedRetry::default();
    let reconciled = loop {
        let error = match state.connect.reconcile(state).await {
            Ok(mode) => break Ok(mode),
            Err(error) => error,
        };
        let relay_away = matches!(&error, ConnectError::Relay(_)) && error.is_retryable();
        match retry.next(&error, error.is_retryable(), relay_away) {
            Next::GiveUp => break Err(error),
            Next::Wait(delay) => tokio::time::sleep(delay).await,
            Next::WindowClosed(delay) => {
                eprintln!(
                    "T3 Connect relay is still unavailable; retrying the desired link in the \
                     background: {error}"
                );
                tokio::time::sleep(delay).await;
            }
        }
    };
    match reconciled {
        Ok(mode) => {
            if mode.is_some() {
                eprintln!("T3 Connect desired link reconciled on startup");
            }
            mode
        }
        Err(error) => {
            eprintln!("Failed to reconcile T3 Connect desired link on startup: {error}");
            None
        }
    }
}

async fn restore_link(state: SharedState) {
    let connect = &state.connect;
    let configured = public_config::configured();
    let desired = configured
        .then(|| config::desired_link(&connect.secrets))
        .transpose()
        .unwrap_or_else(|error| {
            eprintln!("Failed to read the desired T3 Connect link: {error}");
            None
        })
        .flatten();
    // An old managed configuration must not expose a host that only publishes.
    let publish_only = desired == Some(LinkMode::PublishOnly);
    let started = !publish_only && start_confirmed(connect).await;
    let enrollment = async {
        if configured {
            enroll(&state, started).await;
        }
    };
    let restore = async {
        if !started && !publish_only {
            let mut bytes = [0; 4];
            // Without randomness the first call is only not spread out.
            let _ = getrandom::fill(&mut bytes);
            let jitter = u32::from_le_bytes(bytes) % FIRST_REGISTRATION_JITTER_MS;
            tokio::time::sleep(Duration::from_millis(jitter.into())).await;
        }
        let registration = if publish_only {
            Some(Registration::NotLinked)
        } else {
            register(&state, started).await
        };
        match registration {
            None if !started => {
                start_confirmed(connect).await;
            }
            Some(Registration::RecoveryRequired(config)) => {
                connect.runtime.request_recovery(config)
            }
            Some(Registration::NotLinked) if desired.is_some() => {
                if reconcile(&state).await == Some(LinkMode::Managed) {
                    register_after_link(&state, started).await;
                }
            }
            _ => {}
        }
    };
    tokio::join!(enrollment, restore);
}

/// `runHostEnrollment`: polls while `t3 connect --for` waits for an approval, fast at first and
/// then once a minute. It never ends, as a request can be filed at any time.
async fn enroll(state: &SharedState, started: bool) {
    let mut active_since: Option<Instant> = None;
    loop {
        let keep_going = enroll_once(state, started).await.unwrap_or_else(|error| {
            eprintln!("T3 Connect host enrollment poll failed: {error}");
            true
        });
        active_since = keep_going.then(|| active_since.unwrap_or_else(Instant::now));
        let fast = active_since.is_some_and(|since| since.elapsed() < FAST_POLL_WINDOW);
        tokio::time::sleep(if fast { FAST_POLL } else { SLOW_POLL }).await;
    }
}

async fn enroll_once(
    state: &SharedState,
    started: bool,
) -> Result<bool, host_request::HostRequestError> {
    let connect = &state.connect;
    let (request, challenge) = match connect.host(state)?.poll().await? {
        Step::Done => return Ok(false),
        Step::Again => return Ok(true),
        Step::Link(request, challenge) => (request, challenge),
    };
    let linked = connect
        .link_from_host_request(state, &request, &challenge)
        .await;
    // A failed install can still leave a usable link, which a registration brings up.
    if !matches!(linked, Ok(false)) {
        if linked.is_ok() {
            eprintln!("T3 Connect host request linked");
        }
        register_after_link(state, started).await;
    }
    let Err(error) = linked else {
        return Ok(false);
    };
    let message = error.to_string();
    eprintln!(
        "T3 Connect host enrollment could not link yet: {} {message}",
        request.request_id
    );
    host_request::update(&connect.secrets, &request.request_id, |request| {
        request.last_error = Some(message);
    })
    .await?;
    Ok(true)
}

/// Asks the relay to deliver the webhooks it held while this environment was offline.
async fn wake_held_hooks(state: SharedState) {
    let connect: &Arc<Connect> = &state.connect;
    loop {
        connect.runtime.tunnel_connected().await;
        reachability::debounce(WAKE_DEBOUNCE, || connect.runtime.tunnel_connected()).await;
        let hold = connect.secrets.text(HOLD_WEBHOOKS);
        if !hold.is_ok_and(|hold| hold.as_deref() == Some("true")) {
            continue;
        }
        let mut attempt = 0;
        let woken = loop {
            let woken = connect
                .environment_post(&state, &connect.http, "hooks/wake", None, |body| {
                    body["pending"].as_bool()
                })
                .await;
            match woken {
                Err(_) if attempt < WAKE_RETRIES => {
                    tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
                    attempt += 1;
                }
                other => break other,
            }
        };
        match woken {
            Ok(Some(true)) => eprintln!("T3 Connect is delivering held webhook requests"),
            Ok(_) => {}
            Err(error) => eprintln!(
                "Could not ask T3 Connect to deliver held webhook requests: {}",
                error.message
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_closes_once_and_only_an_absent_relay_is_waited_for_after_it() {
        let error = ConnectError::internal("no");
        let mut retry = WindowedRetry::default();
        assert!(matches!(retry.next(&error, true, false), Next::Wait(_)));
        retry.started = Instant::now().checked_sub(REGISTRATION_WINDOW);
        assert!(matches!(
            retry.next(&error, true, true),
            Next::WindowClosed(_)
        ));
        assert!(matches!(retry.next(&error, false, true), Next::Wait(_)));
        assert!(matches!(retry.next(&error, true, false), Next::GiveUp));
    }

    #[test]
    fn recoveries_in_a_row_wait_longer() {
        let soon = Some(Duration::from_secs(5));
        let doubled = next_cooldown(RECOVERY_COOLDOWN, soon);
        assert_eq!(doubled, RECOVERY_COOLDOWN * 2);
        assert_eq!(
            next_cooldown(RECOVERY_COOLDOWN_MAX, soon),
            RECOVERY_COOLDOWN_MAX
        );
        let settled = Some(doubled + RECOVERY_SETTLED);
        assert_eq!(next_cooldown(doubled, settled), RECOVERY_COOLDOWN);
    }
}
