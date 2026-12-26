//! "Update everything": this app, the servers of its machines and the agents' programs on them in
//! one go, and the change of the update track, which moves the app and the servers.

mod capsule;
mod dialog;
mod notes_card;
mod pill;
mod plan;
mod progress;
mod providers;
mod run;
mod track;

use gpui_kit::{App, AppContext as _, Entity, Global, SharedString};
use t3_client::t3_protocol::shell::ServerKey;
use tokio::sync::oneshot;

pub use dialog::{OpenUpdates, UpdatesDialog};
pub use pill::UpdatePill;
pub use providers::check as check_providers;
pub use track::{is_app_off_track, track_row};

use crate::VERSION;
use crate::app_update::{self, Action};
use crate::session::{Session, release_channel};
use plan::{Host, Release, Row, Servers};
use providers::Candidate;

pub struct Everything {
    session: Entity<Session>,
    pub run: Option<progress::Run>,
    /// Decides about the restart that is counted down.
    restart: Option<oneshot::Sender<bool>>,
    /// The dialog about the update track is open.
    is_asking: bool,
}

struct Shared(Entity<Everything>);

impl Global for Shared {}

pub fn start(session: &Entity<Session>, cx: &mut App) {
    if cx.has_global::<Shared>() {
        return;
    }
    let everything = cx.new(|_| Everything {
        session: session.clone(),
        run: None,
        restart: None,
        is_asking: false,
    });
    cx.observe(&everything, |_, cx| cx.refresh_windows())
        .detach();
    cx.set_global(Shared(everything.clone()));
    everything.update(cx, Everything::resume);
}

fn of(cx: &App) -> Option<Entity<Everything>> {
    cx.try_global::<Shared>().map(|shared| shared.0.clone())
}

/// Whether an update of everything runs: a second one would replace its progress.
pub fn is_running(cx: &App) -> bool {
    of(cx).is_some_and(|everything| everything.read(cx).run.is_some())
}

/// `managedUpdatesDenial`: who keeps this computer's updates off.
pub fn managed_denial(session: &Session) -> Option<SharedString> {
    let policy = &session.primary().server_config["managedPolicy"];
    let organization = policy["organization"].as_str().unwrap_or_default();
    (policy["limits"]["updates"]["mode"] == "off")
        .then(|| tr!("{organization} manages T3 Code updates.", organization).into())
}

/// What a click on "Update" does.
#[derive(Default)]
pub struct Plan {
    /// This app goes to it in the same run.
    app_version: Option<String>,
    downloads_app: bool,
    servers: Servers,
    providers: Vec<(ServerKey, Vec<Candidate>)>,
    /// The run changes the track instead of updating.
    release: Option<Release>,
}

/// A machine whose threads an update interrupts.
struct Restart {
    key: ServerKey,
    continues_threads: bool,
}

/// A plan as the dialog shows it (`useUpdateEverything`).
pub struct View {
    plan: Plan,
    rows: Vec<Row>,
    restarts: Vec<Restart>,
    version: Option<SharedString>,
    summary: String,
}

impl View {
    /// `newest`: what the registry knows, which can be newer than what this app's check found.
    fn update(newest: Option<&str>, session: &Session, cx: &App) -> Self {
        let state = app_update::of(cx).map(|updates| updates.read(cx).state.clone());
        let action = state
            .as_ref()
            .map_or(Action::None, app_update::State::action);
        let app_version = state
            .as_ref()
            .filter(|_| action != Action::None)
            .and_then(|state| state.version().map(str::to_owned));
        let hosts = Host::all(session);
        // Servers never get ahead of this app, a preview build has no track, and what manages a
        // machine can install from a mirror that is behind the registry.
        let is_managed = |host: &Host| {
            host.config
                .is_some_and(|config| !config["managedPolicy"].is_null())
        };
        let newest = newest.filter(|_| {
            app_version.is_some()
                && release_channel(VERSION) != "preview"
                && !hosts.iter().any(is_managed)
        });
        let target = plan::fleet_version(app_version.as_deref().unwrap_or(VERSION), newest);
        let plan = Plan {
            downloads_app: action == Action::Download,
            app_version,
            servers: plan::servers_to_update(&hosts, &target),
            providers: providers::updatable(session),
            release: None,
        };
        Self::new(plan, &hosts)
    }

    fn switch(release: &Release, moves_app: bool, session: &Session) -> Self {
        let hosts = Host::all(session);
        let plan = Plan {
            app_version: moves_app.then(|| release.version.clone()),
            downloads_app: false,
            servers: plan::servers_to_switch(&hosts, release),
            providers: Vec::new(),
            release: Some(release.clone()),
        };
        Self::new(plan, &hosts)
    }

    fn new(plan: Plan, hosts: &[Host]) -> Self {
        let updates_app = plan.app_version.is_some();
        let rows = plan::rows(hosts, updates_app, &plan.servers, &plan.providers);
        let moved: Vec<&crate::session::server_update::Target> = plan
            .servers
            .targets
            .iter()
            .filter(|target| !target.is_track_only)
            .collect();
        let restarts = hosts.iter().filter(|host| {
            let restarts = moved.iter().any(|target| target.key == host.key);
            host.config.is_some() && host.is_connected && (restarts || updates_app && host.is_own)
        });
        let restarts = restarts.map(|host| Restart {
            key: host.key,
            continues_threads: host.continues_threads,
        });
        let servers = moved
            .iter()
            .find(|target| target.method != "desktop-managed");
        let version = (plan.app_version.as_ref()).or(servers.map(|target| &target.version));
        let summary = plan::update_sentence(plan::Counts {
            app: updates_app,
            servers: moved.len(),
            providers: provider_count(&plan),
            provider_machines: plan.providers.len(),
        });
        Self {
            version: version.map(|version| version.clone().into()),
            summary,
            restarts: restarts.collect(),
            rows,
            plan,
        }
    }

    fn has_updates(&self) -> bool {
        !self.plan.servers.targets.is_empty() || !self.plan.providers.is_empty()
    }
}

/// A provider that several machines update counts once.
fn provider_count(plan: &Plan) -> usize {
    let names = plan.providers.iter().flat_map(|(_, candidates)| candidates);
    let names: std::collections::HashSet<&str> = names.map(|one| one.name.as_str()).collect();
    names.len()
}
