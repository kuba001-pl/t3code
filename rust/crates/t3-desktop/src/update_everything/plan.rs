//! Which machines an update or a change of the track moves, and why it leaves the others
//! (`updateEverything.logic.ts`).

use gpui_kit::SharedString;
use serde_json::Value;
use t3_client::t3_protocol::semver::compare_versions;
use t3_client::t3_protocol::shell::ServerKey;

use super::providers::Candidate;
use crate::app_update::Track;
use crate::i18n::{meaning, t};
use crate::session::server_update::{Target, Update, is_behind};
use crate::session::{Session, release_channel};

/// A machine as far as a plan asks (`UpdateEverythingMachine`).
pub struct Host<'a> {
    pub key: ServerKey,
    pub label: &'a str,
    /// Nothing before the server has answered once.
    pub config: Option<&'a Value>,
    pub is_connected: bool,
    pub error: Option<SharedString>,
    /// Its saved connection is off, so it never connects.
    pub is_off: bool,
    /// This app runs its server, which updates with it.
    pub is_own: bool,
    pub may_maintain: bool,
    pub is_updating: bool,
    pub continues_threads: bool,
}

impl<'a> Host<'a> {
    pub fn all(session: &'a Session) -> Vec<Self> {
        let machines = session.machines.iter();
        machines
            .map(|machine| {
                let config = &machine.server_config;
                let update = session.server_update(machine.key);
                Self {
                    key: machine.key,
                    label: &machine.saved.label,
                    config: config["environment"].is_object().then_some(config),
                    is_connected: machine.is_connected(),
                    error: machine.failure(),
                    is_off: !machine.saved.enabled,
                    is_own: machine.saved.own,
                    may_maintain: machine.may("environment:maintain"),
                    is_updating: matches!(update, Some(Update::Running(_))),
                    continues_threads: machine.server_settings["continueThreadsAfterServerUpdate"]
                        == true,
                }
            })
            .collect()
    }

    fn unavailable(&self) -> Option<SharedString> {
        let reason = if self.is_off {
            t("turned off")
        } else if !self.is_connected {
            return Some(
                self.error
                    .clone()
                    .unwrap_or_else(|| t("not connected").into()),
            );
        } else if self.config.is_none() {
            t("still loading")
        } else if !self.may_maintain {
            t("no permission")
        } else if self.is_updating {
            t("already updating")
        } else {
            return None;
        };
        Some(reason.into())
    }

    fn skipped(&self, reason: impl Into<SharedString>) -> Skipped {
        Skipped {
            key: self.key,
            label: self.label.to_owned(),
            reason: reason.into(),
        }
    }
}

/// `resolveServerSelfUpdateCapability`.
fn method(config: &Value) -> Option<&str> {
    config["environment"]["capabilities"]["serverSelfUpdate"].as_str()
}

const DESKTOP: &str = "desktop-managed";

fn version(config: &Value) -> &str {
    let version = config["environment"]["serverVersion"].as_str();
    version.unwrap_or_default()
}

/// The database a server runs on.
pub fn migration(config: &Value) -> Option<i64> {
    config["environment"]["databaseMigration"].as_i64()
}

fn capability(config: &Value, name: &str) -> bool {
    config["environment"]["capabilities"][name] == true
}

/// The newest release on the track the machines change to (`ChannelSwitchRelease`).
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub track: Track,
    pub version: String,
    pub migration: Option<i64>,
}

#[derive(Debug)]
pub struct Skipped {
    pub key: ServerKey,
    pub label: String,
    pub reason: SharedString,
}

#[derive(Debug, Default)]
pub struct Servers {
    pub targets: Vec<Target>,
    pub skipped: Vec<Skipped>,
}

/// `managedMachineUpdateDenial`: the server refuses with the same words. `target` is unknown
/// where the machine picks its own version.
fn denial(config: &Value, target: Option<&str>) -> Option<String> {
    let policy = &config["managedPolicy"];
    let limits = &policy["limits"]["updates"];
    let organization = policy["organization"].as_str().unwrap_or_default();
    if limits["mode"] == "off" {
        return Some(tr!("{organization} manages T3 Code updates.", organization));
    }
    let is_stable = target.is_none_or(|target| release_channel(target) == "stable");
    (limits["allowNightly"] == false && !is_stable).then(|| {
        tr!(
            "{organization} manages T3 Code updates. Only stable releases can be installed.",
            organization
        )
    })
}

/// `resolveFleetTargetVersion`: servers go to the newest release of the app's track, which this
/// app's own check may not have found yet.
pub fn fleet_version(own: &str, newest: Option<&str>) -> String {
    let newer = newest.filter(|newest| {
        release_channel(newest) == release_channel(own) && compare_versions(newest, own).is_gt()
    });
    newer.unwrap_or(own).to_owned()
}

/// `collectServerUpdateTargets`. The updater of each server checks the release itself before it
/// restarts.
pub fn servers_to_update(hosts: &[Host], target: &str) -> Servers {
    let mut servers = Servers::default();
    for host in hosts.iter().filter(|host| !host.is_own) {
        let runs = host.config.map(version).unwrap_or_default();
        if host.config.is_some() && !is_behind(runs, target) {
            continue;
        }
        match server_to_update(host, target) {
            Ok(target) => servers.targets.push(target),
            Err(reason) => servers.skipped.push(host.skipped(reason)),
        }
    }
    servers
}

fn server_to_update(host: &Host, target: &str) -> Result<Target, SharedString> {
    let not_connected = || SharedString::from(t("not connected"));
    if let Some(reason) = host.unavailable() {
        return Err(reason);
    }
    let config = host.config.ok_or_else(not_connected)?;
    let method = method(config);
    let is_desktop = method == Some(DESKTOP);
    if let Some(denial) = denial(config, (!is_desktop).then_some(target)) {
        return Err(denial.into());
    }
    let Some(method) = method else {
        return Err(t("needs a manual update").into());
    };
    if is_desktop && !capability(config, "desktopAppUpdate") {
        return Err(t("update T3 Code on that machine").into());
    }
    let channel = release_channel(version(config));
    // A desktop app installs the newest release of its own track. Nightly builds are ahead of
    // Stable, so one behind a stable version has something newer; the reverse may not.
    if channel != release_channel(target) && (!is_desktop || channel == "stable") {
        return Err(tr!("on the {channel} channel", channel).into());
    }
    Ok(Target {
        key: host.key,
        label: host.label.to_owned(),
        method: method.to_owned(),
        version: target.to_owned(),
        track: None,
        migration: None,
        is_track_only: false,
    })
}

/// Stable and Nightly are built from their own commits, so either can have migrations the other
/// does not know.
enum Block {
    OldServer,
    OldRelease,
    Unsupported,
}

fn block(from: &str, release: &Release, database: Option<i64>) -> Option<Block> {
    if Track::of(from) == release.track {
        return None;
    }
    let Some(database) = database else {
        return Some(Block::OldServer);
    };
    let Some(known) = release.migration else {
        return Some(Block::OldRelease);
    };
    (database > known).then_some(Block::Unsupported)
}

fn block_reason(from: &str, release: &Release, database: Option<i64>) -> Option<String> {
    let block = block(from, release, database)?;
    let (from, to) = (Track::of(from).label(), release.track.label());
    let version = &release.version;
    Some(match block {
        Block::OldServer => tr!(
            "its server predates database checks; update it on {from} first",
            from
        ),
        Block::OldRelease => tr!(
            "{version} predates database checks; wait for a newer {to} release",
            version,
            to
        ),
        Block::Unsupported => tr!(
            "its database has changes {version} does not support yet; stay on {from} until {to} has them",
            version,
            from,
            to
        ),
    })
}

/// `localSwitchBlockReason`: why the server this app runs keeps it from changing its track.
/// `own`: whether that server is connected, and its database; nothing when the app runs none.
pub fn own_block(release: &Release, own: Option<(bool, Option<i64>)>) -> Option<String> {
    let (is_connected, database) = own?;
    if Track::own() == release.track {
        return None;
    }
    if !is_connected {
        return Some(t("This app cannot switch: its server is not connected, so its database cannot be checked.").to_owned());
    }
    let block = block(crate::VERSION, release, database)?;
    let (from, to) = (Track::own().label(), release.track.label());
    let version = &release.version;
    Some(match block {
        Block::OldServer => tr!(
            "This app cannot switch: its server predates database checks; update it on {from} first.",
            from
        ),
        Block::OldRelease => tr!(
            "This app cannot switch: {version} predates database checks; wait for a newer {to} release.",
            version,
            to
        ),
        Block::Unsupported => tr!(
            "This app cannot switch: its database has changes {version} does not support yet; stay on {from} until {to} has them.",
            version,
            from,
            to
        ),
    })
}

fn is_on(version: &str, track: Track) -> bool {
    release_channel(version) != "preview" && Track::of(version) == track
}

/// `trackSwitchMove`: how a change of the track moves a machine, or why it never can from here.
fn track_move(config: &Value, is_on_track: bool) -> Result<&str, &'static str> {
    if release_channel(version(config)) == "preview" {
        return Err(t("runs a preview build"));
    }
    let method = method(config).ok_or_else(|| t("needs a manual update"))?;
    if method != DESKTOP {
        return Ok(method);
    }
    if !capability(config, "desktopAppChannelSwitch") {
        return Err(if is_on_track {
            t("update T3 Code on that machine")
        } else {
            t("change the update track on that machine")
        });
    }
    // The Mac updater renames the app for the new track and then cannot open it again.
    if !is_on_track && config["environment"]["platform"]["os"] == "darwin" {
        return Err(t("switch the Mac app on that Mac"));
    }
    Ok(method)
}

/// `awaitsTrackSwitch`: a machine on the other track that trying again can still move.
pub fn awaits_track(host: &Host, track: Track) -> bool {
    host.is_connected
        && host.may_maintain
        && !host.is_own
        && host.config.is_some_and(|config| {
            !is_on(version(config), track) && track_move(config, false).is_ok()
        })
}

/// `collectChannelSwitchTargets`.
pub fn servers_to_switch(hosts: &[Host], release: &Release) -> Servers {
    let mut servers = Servers::default();
    for host in hosts.iter().filter(|host| !host.is_own) {
        match server_to_switch(host, release) {
            Ok(target) => servers.targets.extend(target),
            Err(reason) => servers.skipped.push(host.skipped(reason)),
        }
    }
    servers
}

fn server_to_switch(host: &Host, release: &Release) -> Result<Option<Target>, SharedString> {
    let target = |method: &str, version: &str, is_track_only: bool| Target {
        key: host.key,
        label: host.label.to_owned(),
        method: method.to_owned(),
        version: version.to_owned(),
        track: (method == DESKTOP).then_some(release.track),
        migration: release.migration,
        is_track_only,
    };
    let is_on_track = |config| is_on(version(config), release.track);
    // One that has nothing to install can still have the other track saved.
    if let Some(config) = host.config
        && is_on_track(config)
        && !is_behind(version(config), &release.version)
    {
        let saves = track_move(config, true) == Ok(DESKTOP)
            && host.unavailable().is_none()
            && denial(config, Some(&release.version)).is_none();
        return Ok(saves.then(|| target(DESKTOP, version(config), true)));
    }
    if let Some(reason) = host.unavailable() {
        return Err(reason);
    }
    let Some(config) = host.config else {
        return Err(t("not connected").into());
    };
    if let Some(denial) = denial(config, Some(&release.version)) {
        return Err(denial.into());
    }
    let method = track_move(config, is_on_track(config))?;
    if let Some(reason) = block_reason(version(config), release, migration(config)) {
        return Err(reason.into());
    }
    // The launcher of a service takes only newer versions.
    if method == "boot-service" && compare_versions(&release.version, version(config)).is_le() {
        let channel = release.track.channel();
        let command = format!("t3 update --channel {channel} --allow-downgrade");
        return Err(tr!("run `{command}` there", command).into());
    }
    Ok(Some(target(method, &release.version, false)))
}

/// What a machine's row says about T3 Code on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    ThisApp,
    Server,
    DesktopApp,
}

impl Place {
    pub fn label(self) -> &'static str {
        match self {
            Self::ThisApp => t("This app"),
            Self::Server => t("Server"),
            Self::DesktopApp => t("Desktop app"),
        }
    }
}

/// `UpdateEverythingRow`.
#[derive(Clone, Debug)]
pub struct Row {
    /// Nothing for this app while it runs no server.
    pub key: Option<ServerKey>,
    pub label: SharedString,
    pub place: Option<Place>,
    pub skipped: Option<SharedString>,
    pub providers: Vec<String>,
}

/// `describeUpdateEverything`: one row to a machine, this app's first.
pub fn rows(
    hosts: &[Host],
    updates_app: bool,
    servers: &Servers,
    providers: &[(ServerKey, Vec<Candidate>)],
) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    let mut row = |key: Option<ServerKey>, label: &str, change: &dyn Fn(&mut Row)| {
        let at = rows.iter().position(|row| row.key == key);
        let at = at.unwrap_or_else(|| {
            rows.push(Row {
                key,
                label: label.to_owned().into(),
                place: None,
                skipped: None,
                providers: Vec::new(),
            });
            rows.len() - 1
        });
        change(&mut rows[at]);
    };
    if updates_app {
        let is_app = |row: &mut Row| row.place = Some(Place::ThisApp);
        let mut own = hosts.iter().filter(|host| host.is_own).peekable();
        if own.peek().is_none() {
            row(None, t("This app"), &is_app);
        }
        for host in own {
            row(Some(host.key), host.label, &is_app);
        }
    }
    for target in servers
        .targets
        .iter()
        .filter(|target| !target.is_track_only)
    {
        let place = match target.method == DESKTOP {
            true => Place::DesktopApp,
            false => Place::Server,
        };
        row(Some(target.key), &target.label, &|row| {
            row.place = Some(place);
        });
    }
    for (key, candidates) in providers {
        let label = hosts.iter().find(|host| host.key == *key);
        row(Some(*key), label.map_or("", |host| host.label), &|row| {
            row.providers = candidates.iter().map(|one| one.name.clone()).collect();
        });
    }
    for skipped in &servers.skipped {
        row(Some(skipped.key), &skipped.label, &|row| {
            row.skipped = Some(skipped.reason.clone());
        });
    }
    rows
}

/// What an update is about, for the sentences about it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counts {
    pub app: bool,
    pub servers: usize,
    pub providers: usize,
    pub provider_machines: usize,
}

/// "Update this app, 2 servers, and 3 providers".
pub fn update_sentence(counts: Counts) -> String {
    let Counts {
        app,
        servers,
        providers,
        provider_machines: machines,
    } = counts;
    match (app, servers > 0, providers > 0) {
        (true, true, true) => tr!(
            "Update this app, {servers} servers, and {providers} providers",
            servers,
            providers
        ),
        (true, true, false) => tr!("Update this app and {servers} servers", servers),
        (true, false, true) => tr!("Update this app and {providers} providers", providers),
        (false, true, true) => tr!(
            "Update {servers} servers and {providers} providers",
            servers,
            providers
        ),
        (true, false, false) => t("Update this app").to_owned(),
        (false, true, false) => tr!("Update {servers} servers", servers),
        (false, false, true) if machines > 1 => tr!(
            "Update {providers} providers on {machines} machines",
            providers,
            machines
        ),
        (false, false, true) => tr!("Update {providers} providers", providers),
        (false, false, false) => tr!("Update {items}", items = ""),
    }
}

/// The same once it is done.
pub fn updated_sentence(counts: Counts) -> Option<String> {
    let Counts {
        app,
        servers,
        providers,
        ..
    } = counts;
    Some(match (app, servers > 0, providers > 0) {
        (true, true, true) => tr!(
            "Updated this app, {servers} servers, and {providers} providers",
            servers,
            providers
        ),
        (true, true, false) => tr!("Updated this app and {servers} servers", servers),
        (true, false, true) => tr!("Updated this app and {providers} providers", providers),
        (false, true, true) => tr!(
            "Updated {servers} servers and {providers} providers",
            servers,
            providers
        ),
        (true, false, false) => t("Updated this app").to_owned(),
        (false, true, false) => tr!("Updated {servers} servers", servers),
        (false, false, true) => tr!("Updated {providers} providers", providers),
        (false, false, false) => return None,
    })
}

/// "Laptop, Desk, and Server".
pub fn joined(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first, second] => tr!("{first} and {second}", first, second),
        [items @ .., last] => {
            let items = items.join(", ");
            tr!("{items}, and {last}", items, last)
        }
    }
}

/// "Update", the answer.
pub fn update_verb() -> &'static str {
    meaning(0x14eb_31f3_eb6d_da11, "Update")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NIGHTLY: &str = "0.9.1-nightly.20261201.7";

    fn host<'a>(label: &'a str, config: &'a Value) -> Host<'a> {
        Host {
            key: label.len() as ServerKey,
            label,
            config: Some(config),
            is_connected: true,
            error: None,
            is_off: false,
            is_own: false,
            may_maintain: true,
            is_updating: false,
            continues_threads: false,
        }
    }

    fn config(version: &str, method: &str, migration: Option<i64>) -> Value {
        json!({ "environment": {
            "serverVersion": version,
            "databaseMigration": migration,
            "platform": { "os": "linux" },
            "capabilities": {
                "serverSelfUpdate": method,
                "desktopAppUpdate": true,
                "desktopAppChannelSwitch": true,
            },
        }})
    }

    fn reasons(servers: &Servers) -> Vec<&str> {
        let reasons = servers.skipped.iter().map(|one| one.reason.as_ref());
        reasons.collect()
    }

    #[test]
    fn a_track_changes_only_where_the_release_knows_the_database() {
        let release = Release {
            track: Track::Stable,
            version: "0.9.1".into(),
            migration: Some(100),
        };
        let configs = [
            config(NIGHTLY, "respawn", Some(100)),
            config(NIGHTLY, "respawn", Some(101)),
            config(NIGHTLY, "respawn", None),
            // The version it would go back to is older than the one there.
            config("0.10.0-nightly.20261202.1", "boot-service", Some(100)),
            config("0.9.1-preview.20261202.1", "respawn", Some(100)),
            // Nothing to install, but its app may have the other track saved.
            config("0.9.1", "desktop-managed", Some(100)),
            config("0.9.1", "respawn", Some(100)),
        ];
        let labels = ["a", "bb", "ccc", "dddd", "eeeee", "ffffff", "ggggggg"];
        let hosts: Vec<Host> = labels
            .iter()
            .zip(&configs)
            .map(|(l, c)| host(l, c))
            .collect();
        let servers = servers_to_switch(&hosts, &release);
        let moved: Vec<_> = servers
            .targets
            .iter()
            .map(|t| (t.key, t.is_track_only))
            .collect();
        assert_eq!(moved, [(1, false), (6, true)]);
        assert_eq!(
            reasons(&servers),
            [
                "its database has changes 0.9.1 does not support yet; stay on Nightly until Stable has them",
                "its server predates database checks; update it on Nightly first",
                "run `t3 update --channel stable --allow-downgrade` there",
                "runs a preview build",
            ]
        );
        // Rows and counts leave out what only saves a track.
        assert_eq!(rows(&hosts, false, &servers, &[]).len(), 5);
    }

    #[test]
    fn an_update_leaves_the_other_track_and_what_cannot_update_itself() {
        let configs = [
            config("0.8.0", "respawn", None),
            config("0.9.0", "respawn", None),
            config("0.8.0-nightly.20261101.1", "respawn", None),
            config("0.8.0-nightly.20261101.1", "desktop-managed", None),
            json!({ "environment": { "serverVersion": "0.8.0", "capabilities": {} } }),
        ];
        let labels = ["a", "bb", "ccc", "dddd", "eeeee"];
        let mut hosts: Vec<Host> = labels
            .iter()
            .zip(&configs)
            .map(|(l, c)| host(l, c))
            .collect();
        let mut own = host("own", &configs[0]);
        own.is_own = true;
        hosts.push(own);
        let servers = servers_to_update(&hosts, "0.9.0");
        let moved: Vec<_> = servers.targets.iter().map(|target| target.key).collect();
        assert_eq!(moved, [1, 4]);
        assert_eq!(
            reasons(&servers),
            ["on the nightly channel", "needs a manual update"]
        );
    }
}
