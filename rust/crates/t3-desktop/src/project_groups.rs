//! Projects that are one repository, on one machine or several (`state/projectGrouping.ts`).

use std::collections::HashMap;

use gpui_kit::{App, Entity};
use serde_json::Value;
use t3_client::t3_protocol::common::{ProjectId, new_id};
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey};

use crate::i18n::t;
use crate::session::Session;
use crate::settings::store::ClientSettings;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Grouping {
    Repository,
    /// A folder inside a repository is its own project.
    RepositoryPath,
    Separate,
}

impl Grouping {
    pub fn current(cx: &App) -> Self {
        let settings = cx.try_global::<ClientSettings>();
        let mode = settings.and_then(|settings| settings.values.get("sidebarProjectGroupingMode"));
        Self::named(mode.and_then(Value::as_str).unwrap_or_default())
    }

    fn named(mode: &str) -> Self {
        match mode {
            "separate" => Self::Separate,
            "repository_path" => Self::RepositoryPath,
            _ => Self::Repository,
        }
    }

    /// `resolveProjectGroupingMode`: a checkout's own rule, else everyone's.
    fn of(project: &ProjectShell, session: &Session, cx: &App) -> Self {
        let settings = cx.try_global::<ClientSettings>();
        let rules = settings.and_then(|settings| settings.values.get(RULES));
        let own = rules
            .filter(|rules| rules.as_object().is_some_and(|rules| !rules.is_empty()))
            .and_then(|rules| rules[rule_key(project, session)].as_str());
        own.map_or_else(|| Self::current(cx), Self::named)
    }
}

/// The setting that keeps the checkouts' own rules.
pub const RULES: &str = "sidebarProjectGroupingOverrides";

/// `derivePhysicalProjectKey`: what a checkout's own rule is kept under.
pub fn rule_key(project: &ProjectShell, session: &Session) -> String {
    let environment = session.machine(project.server).environment_id();
    let path = match project.workspace_root.trim_end_matches('/') {
        "" => "/",
        path => path,
    };
    format!("{}:{path}", environment.unwrap_or_default())
}

/// The projects of one repository, as one entry.
pub struct Group<'a> {
    /// What a saved choice of this entry is kept under.
    pub key: String,
    pub label: String,
    /// The checkout a new thread starts in unless one is asked for.
    pub representative: &'a ProjectShell,
    pub members: Vec<&'a ProjectShell>,
}

impl Group<'_> {
    pub fn contains(&self, id: &ProjectId) -> bool {
        self.members.iter().any(|member| member.id == *id)
    }

    /// Pinning writes every checkout, so any pinned one stands for the group.
    pub fn is_pinned(&self) -> bool {
        self.members.iter().any(|member| is_pinned(member))
    }

    pub fn is_archived(&self) -> bool {
        (self.members.iter()).all(|member| has_stamp(member, "archivedAt"))
    }

    /// `canPinProjectGroup`: older servers drop the pin.
    pub fn can_pin(&self, session: &Session) -> bool {
        (self.members.iter()).all(|member| {
            session
                .machine(member.server)
                .supports("projectOrganization")
        })
    }

    /// `getSidebarProjectPickerEntries`: the checkout picking this entry stands for, on the
    /// machine of the project now open when it has one.
    pub fn target(&self, current: Option<&ProjectShell>) -> &ProjectShell {
        let Some(current) = current else {
            return self.representative;
        };
        let mut here = self.members.iter().filter(|m| m.server == current.server);
        let same = here.clone().find(|member| member.id == current.id);
        let root = here.clone().find(|member| is_root(member));
        same.or(root)
            .or_else(|| here.next())
            .map_or(self.representative, |member| member)
    }
}

pub fn has_stamp(project: &ProjectShell, name: &str) -> bool {
    project.extra.get(name).is_some_and(Value::is_string)
}

pub fn is_pinned(project: &ProjectShell) -> bool {
    has_stamp(project, "pinnedAt")
}

/// `setProjectGroupPinned`: writes each checkout in turn, once every machine is connected, and
/// reports the first failure.
pub fn set_pinned(
    session: &Entity<Session>,
    members: Vec<(ServerKey, ProjectId)>,
    pinned: bool,
    cx: &mut App,
) {
    let failure = if pinned {
        t("Failed to pin project")
    } else {
        t("Failed to unpin project")
    };
    update(
        session,
        members,
        serde_json::json!({ "pinned": pinned }),
        failure,
        cx,
    );
}

/// `updateProjectGroup`: the same change to every checkout, in turn.
pub fn update(
    session: &Entity<Session>,
    members: Vec<(ServerKey, ProjectId)>,
    patch: Value,
    failure: &'static str,
    cx: &mut App,
) {
    let report = move |title: String, detail: String, cx: &mut App| {
        let toast = crate::toast::Toast::new(crate::toast::Kind::Error, title);
        crate::toast::show(toast.description(detail), cx);
    };
    let state = session.read(cx);
    let several = members.len() > 1;
    let mut machines = members.iter().map(|(server, _)| state.machine(*server));
    if let Some(away) = machines.find(|machine| !machine.is_connected()) {
        let detail = tr!(
            "Connect {environment} and try again.",
            environment = away.saved.label
        );
        report(failure.into(), detail, cx);
        return;
    }
    let session = session.downgrade();
    cx.spawn(async move |cx| {
        for (server, id) in members {
            let Ok((label, answer)) = session.read_with(cx, |session, _| {
                let mut payload = serde_json::json!({
                    "type": "project.update", "commandId": new_id(), "projectId": id,
                });
                for (key, value) in patch.as_object().into_iter().flatten() {
                    payload[key] = value.clone();
                }
                let label = session.machine(server).saved.label.clone();
                (label, session.call_on(server, "projects.mutate", payload))
            }) else {
                return;
            };
            if let Err(error) = answer.await {
                let title = if several {
                    tr!(
                        "{provider} on {environment}",
                        provider = failure,
                        environment = label
                    )
                } else {
                    failure.to_owned()
                };
                cx.update(|cx| report(title, error.message, cx));
                return;
            }
        }
    })
    .detach();
}

fn identity(project: &ProjectShell) -> Option<&Value> {
    let identity = project.extra.get("repositoryIdentity")?;
    identity.is_object().then_some(identity)
}

fn repository_key(identity: &Value) -> Option<&str> {
    let origin = identity["origin"]["canonicalKey"].as_str();
    origin.or_else(|| identity["canonicalKey"].as_str())
}

fn repository_name(identity: &Value) -> Option<&str> {
    let origin = &identity["origin"];
    if origin.is_object() {
        let name = origin["displayName"].as_str();
        return name.or_else(|| origin["canonicalKey"].as_str());
    }
    identity["displayName"].as_str()
}

pub fn same_repository(a: &ProjectShell, b: &ProjectShell) -> bool {
    canonical_key(a).is_some_and(|a| Some(a) == canonical_key(b))
}

/// Where in its repository a project sits: empty at the root.
pub fn path_in_repository(project: &ProjectShell) -> Option<&str> {
    let root = identity(project)?["rootPath"].as_str()?;
    let root = root.trim_end_matches('/');
    let rest = project.workspace_root.trim_end_matches('/');
    let rest = rest.strip_prefix(root)?;
    match rest.strip_prefix('/') {
        Some(inside) => Some(inside),
        None => rest.is_empty().then_some(""),
    }
}

/// The repository itself, whatever remote it was cloned over.
pub fn canonical_key(project: &ProjectShell) -> Option<String> {
    Some(identity(project)?["canonicalKey"].as_str()?.to_lowercase())
}

/// `changeRequestHost`: the host the project's pull requests are on. Forgejo's includes its port,
/// which only a web address names.
pub fn change_request_host(project: &ProjectShell) -> Option<String> {
    let identity = identity(project)?;
    if identity["provider"] == "forgejo" {
        let addresses = [&identity["webUrl"], &identity["locator"]["remoteUrl"]];
        let web = addresses.into_iter().find_map(|address| {
            let url = url::Url::parse(address.as_str()?).ok()?;
            let host = url
                .host_str()
                .filter(|_| url.scheme().starts_with("http"))?;
            let port = url
                .port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default();
            Some(format!("{host}{port}"))
        });
        if web.is_some() {
            return web;
        }
    }
    let key = canonical_key(project)?;
    key.split('/').next().map(str::to_owned)
}

/// `promptLinkRepositoryOf`: the repository a prompt link names, short where it is on GitHub.
pub fn link_repository(project: &ProjectShell) -> Option<String> {
    let key = repository_key(identity(project)?)?;
    let (host, path) = key.split_once('/')?;
    if host == "github.com" {
        return Some(path.to_owned());
    }
    let url = url::Url::parse(&format!("https://{key}")).ok()?;
    url.host_str()?.contains('.').then(|| url.into())
}

/// `pullRequestFilterProjects`: the projects a list can be narrowed to, one per repository and
/// machine when `by_repository`; what tells two of the same name apart follows the name.
pub fn filter_choices<'a>(
    session: &'a Session,
    projects: impl Iterator<Item = &'a ProjectShell>,
    by_repository: bool,
    selected: Option<&str>,
) -> Vec<(&'a ProjectShell, String)> {
    let mut choices: Vec<(&ProjectShell, String)> = Vec::new();
    for project in projects {
        let repository = canonical_key(project).filter(|_| by_repository);
        let twin = repository.and_then(|repository| {
            choices.iter().position(|(held, _)| {
                held.server == project.server && canonical_key(held).as_ref() == Some(&repository)
            })
        });
        let choice = (project, project.title.clone());
        match twin {
            Some(twin) if selected == Some(project.id.as_str()) => choices[twin] = choice,
            Some(_) => {}
            None => choices.push(choice),
        }
    }
    let machine = |project: &ProjectShell| session.machine(project.server).saved.label.clone();
    let folder = |project: &ProjectShell| project.workspace_root.clone();
    for suffix in [&machine as &dyn Fn(&ProjectShell) -> String, &folder] {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for (_, title) in &choices {
            *counts.entry(title.clone()).or_default() += 1;
        }
        for (project, title) in &mut choices {
            if counts[title.as_str()] > 1 {
                *title = format!("{title} · {}", suffix(project));
            }
        }
    }
    choices.sort_by_cached_key(|(_, title)| title.to_lowercase());
    choices
}

/// The remote a project was cloned from.
pub fn remote(project: &ProjectShell) -> Option<&str> {
    let identity = identity(project)?;
    let locator = identity["locator"]["remoteUrl"].as_str()?;
    Some(identity["origin"]["remoteUrl"].as_str().unwrap_or(locator))
}

/// The repository's name, else the project's.
pub fn display_name(project: &ProjectShell) -> String {
    let name = identity(project).and_then(|identity| identity["displayName"].as_str());
    name.unwrap_or(&project.title).to_owned()
}

fn is_root(project: &ProjectShell) -> bool {
    path_in_repository(project) == Some("")
}

fn custom_title(project: &ProjectShell) -> bool {
    project.extra.get("hasCustomTitle") == Some(&Value::Bool(true))
}

/// `deriveLogicalProjectKey`: equal for projects that are the same one.
fn key(project: &ProjectShell, grouping: Grouping) -> String {
    let repository = identity(project)
        .and_then(repository_key)
        .filter(|_| grouping != Grouping::Separate);
    match (repository, path_in_repository(project)) {
        (Some(key), Some(path)) if grouping == Grouping::RepositoryPath && !path.is_empty() => {
            format!("{key}::{path}")
        }
        (Some(key), _) => key.to_owned(),
        (None, _) => {
            let path = project.workspace_root.trim_end_matches('/');
            format!("\0{}:{path}", project.server)
        }
    }
}

/// The value every member has, when they agree on one.
fn shared<'a>(values: impl Iterator<Item = Option<&'a str>>) -> Option<&'a str> {
    let mut values = values.flatten();
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

/// A folder inside the repository `key` names.
fn names_a_folder(key: &str, project: &ProjectShell) -> bool {
    identity(project).and_then(repository_key) == Some(key)
        && path_in_repository(project).is_some_and(|path| !path.is_empty())
}

/// The titles given by hand to a group's checkouts.
fn renamed<'a>(key: &str, members: &[&'a ProjectShell]) -> impl Iterator<Item = Option<&'a str>> {
    (members.iter())
        .filter(|member| custom_title(member) && !names_a_folder(key, member))
        .map(|member| Some(member.title.as_str()))
}

/// `deriveProjectGroupLabel`.
fn label(key: &str, representative: &ProjectShell, members: &[&ProjectShell]) -> String {
    if members.len() < 2 {
        return representative.title.clone();
    }
    let name = |member: &&ProjectShell| identity(member)?["name"].as_str().map(str::to_owned);
    let names: Vec<Option<String>> = members.iter().map(name).collect();
    let displayed = |member: &&ProjectShell| {
        let identity = identity(member)?;
        repository_name(identity).map(str::to_owned)
    };
    let displays: Vec<Option<String>> = members.iter().map(displayed).collect();
    let title = shared(members.iter().map(|member| Some(member.title.as_str())));
    let known = |title: &str| {
        let mut all = names.iter().chain(&displays);
        all.any(|name| name.as_deref() == Some(title))
    };
    let chosen = shared(renamed(key, members))
        .or_else(|| title.filter(|title| members.iter().any(|m| custom_title(m)) || !known(title)))
        .or_else(|| shared(displays.iter().map(Option::as_deref)))
        .or_else(|| shared(names.iter().map(Option::as_deref)));
    if let Some(chosen) = chosen {
        return chosen.to_owned();
    }
    let whole = identity(representative)
        .filter(|identity| repository_key(identity) == Some(key))
        .and_then(|identity| repository_name(identity).or(identity["name"].as_str()));
    whole.unwrap_or(&representative.title).to_owned()
}

/// Every project, grouped, in the shell's order. "No project" stands alone on each machine.
pub fn groups<'a>(session: &'a Session, cx: &App) -> Vec<Group<'a>> {
    let mut found: Vec<(String, Vec<&ProjectShell>)> = Vec::new();
    for project in &session.shell.projects {
        let key = key(project, Grouping::of(project, session, cx));
        match found.iter_mut().find(|(known, _)| *known == key) {
            Some((_, members)) => members.push(project),
            None => found.push((key, vec![project])),
        }
    }
    let primary = session.primary().key;
    let default = |members: &[&ProjectShell], here: bool| {
        let mut members = (0..members.len())
            .filter(|index| !here || members[*index].server == primary)
            .map(|index| (index, is_root(members[index])));
        let first = members.next()?;
        if first.1 {
            return Some(first.0);
        }
        Some(members.find(|(_, root)| *root).unwrap_or(first).0)
    };
    (found.into_iter())
        .map(|(key, members)| {
            let at = default(&members, true).or_else(|| default(&members, false));
            let representative = members[at.unwrap_or(0)];
            Group {
                key: if key.starts_with('\0') {
                    format!("project:{}", members[0].id)
                } else {
                    key.clone()
                },
                label: label(&key, representative, &members),
                representative,
                members,
            }
        })
        .collect()
}

/// The groups in the sidebar's order: `pickableProjectGroups`, then the archived ones.
pub fn listed<'a>(session: &'a Session, cx: &App) -> Vec<Group<'a>> {
    let mut groups = groups(session, cx);
    sort(&mut groups, session, cx);
    groups.sort_by_key(|group| (group.is_archived(), !group.is_pinned()));
    groups
}

/// The name of every project that shares its group with another; the rest go by their own title.
pub fn shared_names(session: &Session, cx: &App) -> HashMap<ProjectId, String> {
    (groups(session, cx).into_iter())
        .filter(|group| group.members.len() > 1)
        .flat_map(|group| {
            let ids = group.members.into_iter().map(|member| member.id.clone());
            ids.map(move |id| (id, group.label.clone()))
        })
        .collect()
}

/// `resolveProjectDisplayTitle`: a project's own title, unless one of its other checkouts was
/// renamed.
pub fn shown_name(project: &ProjectShell, session: &Session, cx: &App) -> String {
    let key = |project| key(project, Grouping::of(project, session, cx));
    let own = key(project);
    if custom_title(project) || names_a_folder(&own, project) {
        return project.title.clone();
    }
    let projects = session.shell.projects.iter();
    let members: Vec<_> = projects.filter(|p| key(p) == own).collect();
    shared(renamed(&own, &members))
        .unwrap_or(&project.title)
        .to_owned()
}

/// `sortLogicalProjectsForSidebar`: by the "Project order" setting, over the threads listed.
pub fn sort(groups: &mut [Group], session: &Session, cx: &App) {
    let settings = cx.try_global::<ClientSettings>();
    let order = settings.and_then(|settings| settings.values.get("sidebarProjectSortOrder"));
    let created = match order.and_then(Value::as_str) {
        Some("manual") => return,
        order => order == Some("created_at"),
    };
    let time = |stamp: &str| crate::time::parse_iso_ms(stamp).unwrap_or(i64::MIN);
    let mut latest: HashMap<&ProjectId, i64> = HashMap::new();
    for thread in session.shell.threads.values() {
        if thread.archived_at.is_some() || !session.shell.family.is_listed(thread) {
            continue;
        }
        let used = thread
            .extra
            .get("latestUserMessageAt")
            .and_then(Value::as_str);
        let at = time(if created {
            &thread.created_at
        } else {
            used.unwrap_or(&thread.updated_at)
        });
        let known = latest.entry(&thread.project_id).or_insert(at);
        *known = at.max(*known);
    }
    groups.sort_by_cached_key(|group| {
        let threads = group
            .members
            .iter()
            .filter_map(|member| latest.get(&member.id));
        let own = &group.representative;
        let at = threads.max().copied().unwrap_or_else(|| {
            time(if created {
                &own.created_at
            } else {
                &own.updated_at
            })
        });
        (std::cmp::Reverse(at), group.label.to_lowercase())
    });
}

/// `useLogicalProjectEnvironments`: the project a new thread could start in on each machine that
/// has this one, pinned machines first, then this computer. "No project" is on every machine that
/// offers it, with no project until one is opened there.
pub fn on_machines(
    session: &Session,
    project: &ProjectShell,
    cx: &App,
) -> Vec<(ServerKey, Option<ProjectId>)> {
    let mut found: Vec<(ServerKey, Option<ProjectId>)> = Vec::new();
    if session.machine(project.server).is_scratch_project(project) {
        for machine in &session.machines {
            let offered = machine.is_connected() && machine.scratch_root().is_some();
            if machine.key == project.server {
                found.push((machine.key, Some(project.id.clone())));
            } else if offered {
                let mut projects = session.shell.projects.iter();
                let scratch = projects.find(|project| {
                    project.server == machine.key && machine.is_scratch_project(project)
                });
                found.push((machine.key, scratch.map(|project| project.id.clone())));
            }
        }
    } else {
        let key = |project| key(project, Grouping::of(project, session, cx));
        let wanted = key(project);
        for other in &session.shell.projects {
            let seen = found.iter().any(|(machine, _)| *machine == other.server);
            if !seen && key(other) == wanted {
                found.push((other.server, Some(other.id.clone())));
            }
        }
    }
    let primary = session.primary().key;
    found.sort_by_cached_key(|(key, _)| {
        let machine = session.machine(*key);
        let label = machine.saved.label.to_lowercase();
        (!machine.saved.pinned, *key != primary, label)
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn project(server: ServerKey, root: &str, title: &str, identity: Value) -> ProjectShell {
        let mut project: ProjectShell = serde_json::from_value(json!({
            "id": format!("{server}{root}"), "title": title, "workspaceRoot": root,
            "defaultModelSelection": null, "createdAt": "", "updatedAt": "",
            "repositoryIdentity": identity,
        }))
        .unwrap();
        project.server = server;
        project
    }

    #[test]
    fn one_repository_is_one_project_across_machines() {
        let repository = |root: &str| {
            json!({ "canonicalKey": "github.com/a/app", "rootPath": root,
                "displayName": "a/app", "name": "app" })
        };
        let here = project(1, "/src/app", "app", repository("/src/app"));
        let there = project(
            2,
            "/home/app-copy",
            "app-copy",
            repository("/home/app-copy"),
        );
        let nested = project(1, "/src/app/web", "web", repository("/src/app"));
        let plain = project(1, "/src/app", "app", Value::Null);
        let same = |a, b, grouping| key(a, grouping) == key(b, grouping);
        assert!(same(&here, &there, Grouping::Repository));
        assert!(same(&here, &nested, Grouping::Repository));
        assert!(!same(&here, &nested, Grouping::RepositoryPath));
        assert!(!same(&here, &there, Grouping::Separate));
        assert!(!same(&here, &plain, Grouping::Repository));
        assert_eq!(label("github.com/a/app", &here, &[&here, &there]), "a/app");
        assert_eq!(label("github.com/a/app", &here, &[&here]), "app");
    }
}
