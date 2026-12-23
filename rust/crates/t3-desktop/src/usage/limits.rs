//! What is left of every subscription (`usageLimits.ts`, `usageLimitsCopy.ts`): one row to an
//! account however many machines report it, and the accounts of an agent pooled.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{Value, json};
use t3_client::t3_protocol::config::ServerProvider;
use t3_client::t3_protocol::shell::ServerKey;

use crate::i18n::t;
use crate::settings::pages::providers::driver_label;
pub use crate::thread_details::limits::{antigravity_order, duration, notice};
use crate::time;

const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/#settings/Usage";

/// A counted machine.
pub struct Place<'a> {
    pub key: ServerKey,
    pub label: &'a str,
    pub providers: Vec<&'a ServerProvider>,
    /// `usageLimitSources`.
    pub sources: Vec<Value>,
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn filled(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn checked(limits: &Value) -> Option<i64> {
    time::parse_iso_ms(limits["checkedAt"].as_str()?)
}

/// Whether an account's limits give it no row. Held back for want of access is not a failed read.
fn blocked(limits: &Value) -> bool {
    matches!(
        limits["unavailable"]["reason"].as_str(),
        Some("unsupported" | "probeFailed")
    ) || list(&limits["windows"]).is_empty()
}

/// `providersWithLimits`.
fn limited<'a>(place: &'a Place) -> impl Iterator<Item = (&'a ServerProvider, &'a Value)> {
    (place.providers.iter()).filter_map(|provider| {
        let usable = provider.enabled
            && provider.installed
            && provider.availability.as_deref() != Some("unavailable");
        let limits = provider.extra.get("usageLimits")?;
        usable.then_some((*provider, limits))
    })
}

#[derive(Clone, PartialEq)]
pub struct Window {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub used: f64,
    pub resets: Option<String>,
    minutes: Option<f64>,
}

impl Window {
    pub fn new(value: &Value) -> Self {
        let text = |field: &str| value[field].as_str().unwrap_or_default().to_owned();
        Self {
            id: text("id"),
            kind: text("kind"),
            label: text("label"),
            used: value["usedPercent"].as_f64().unwrap_or_default(),
            resets: value["resetsAt"].as_str().map(str::to_owned),
            minutes: value["windowDurationMins"].as_f64(),
        }
    }

    pub fn resets_at(&self) -> Option<i64> {
        time::parse_iso_ms(self.resets.as_deref()?)
    }

    /// `remainingPercent`.
    pub fn left(&self) -> f64 {
        (100. - self.used.clamp(0., 100.)).round()
    }

    /// `elapsedShare`.
    fn elapsed(&self, now: i64) -> Option<f64> {
        let length = self.minutes.filter(|minutes| *minutes > 0.)? * 60_000.;
        let left = (self.resets_at()? - now) as f64;
        Some(((length - left) / length).clamp(0., 1.))
    }

    /// `paceRemainingPercent`.
    pub fn time_left(&self, now: i64) -> Option<f64> {
        Some(((1. - self.elapsed(now)?) * 100.).round())
    }

    /// `formatResetsIn`: "resets in 2h 5m", with `lead` before the time instead.
    pub fn resets_in(&self, now: i64, short: bool) -> Option<String> {
        Some(match self.resets_at()? - now {
            ..=0 => t("resets now").into(),
            1..60_000 => t("Resets momentarily").into(),
            left if short => format!("↻ {}", duration(left)),
            left => tr!("in {duration}", duration = duration(left)),
        })
    }

    /// `formatResetsIn`.
    pub fn resets_text(&self, now: i64) -> Option<String> {
        Some(match self.resets_at()? - now {
            left @ 60_000.. => tr!("resets in {duration}", duration = duration(left)),
            _ => return self.resets_in(now, false),
        })
    }

    pub fn pace(&self, now: i64) -> Option<Pace> {
        Some(pace(self.used, self.elapsed(now)?))
    }

    /// `WINDOW_KIND_ORDER`, and Antigravity's own.
    fn order(&self, driver: &str) -> (u8, String, u8, String) {
        if driver == "antigravity" {
            return antigravity_order(
                &json!({ "id": self.id, "label": self.label, "kind": self.kind }),
            );
        }
        let rank = match &*self.kind {
            "session" => 0,
            "weekly" => 1,
            "monthly" => 2,
            _ => 3,
        };
        (rank, String::new(), 0, String::new())
    }

    /// `poolKey`: Codex ids name slots; other agents' ids name distinct allowances.
    fn pool(&self, driver: &str) -> String {
        if driver == "codex" {
            self.kind.clone()
        } else {
            format!("{}:{}", self.kind, self.id)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Pace {
    Ahead,
    On,
    Under,
}

fn pace(used: f64, elapsed: f64) -> Pace {
    match used - elapsed * 100. {
        gap if gap > 5. => Pace::Ahead,
        gap if gap < -5. => Pace::Under,
        _ => Pace::On,
    }
}

/// `LimitAccount`.
#[derive(Clone)]
pub struct Account {
    pub key: String,
    pub driver: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub accent: Option<String>,
    /// The machines signed in to it.
    pub places: Vec<(ServerKey, String)>,
    /// The hub it was read through, where no machine is.
    pub source: Option<String>,
    /// Where a reset credit is used, and its input.
    pub redeem: Option<(ServerKey, Value)>,
    pub limits: Value,
    windows: Vec<Window>,
}

impl Account {
    pub fn credits(&self) -> u64 {
        (self.limits["resetCredits"]["availableCount"].as_u64()).unwrap_or_default()
    }

    fn sort_name(&self) -> String {
        let name = self.name.as_ref().or(self.email.as_ref());
        name.unwrap_or(&self.key).to_lowercase()
    }
}

/// Who a login belongs to, where that can be told (`accountKeyResolver`).
#[derive(Default)]
struct Owners(HashMap<String, BTreeSet<String>>);

struct Login<'a> {
    driver: &'a str,
    email: Option<String>,
    workspace: Option<String>,
    limits: &'a Value,
}

impl<'a> Login<'a> {
    fn native(provider: &'a ServerProvider) -> Self {
        static NONE: Value = Value::Null;
        let auth = |field: &str| provider.auth.extra.get(field).and_then(filled);
        Self {
            driver: &provider.driver,
            email: auth("email"),
            workspace: auth("workspaceId"),
            limits: provider.extra.get("usageLimits").unwrap_or(&NONE),
        }
    }

    fn hub(account: &'a Value) -> Self {
        Self {
            driver: account["driver"].as_str().unwrap_or_default(),
            email: filled(&account["email"]),
            workspace: filled(&account["workspaceId"]),
            limits: &account["usageLimits"],
        }
    }

    fn key(&self) -> Option<String> {
        if let Some(email) = &self.email {
            return Some(format!("{}:{}", self.driver, email.to_lowercase()));
        }
        let print = self.limits["credentialFingerprint"].as_str()?;
        Some(format!("{}:credential:{print}", self.driver))
    }
}

impl Owners {
    fn new(places: &[Place]) -> Self {
        let mut owners = Self::default();
        for place in places {
            let native = (place.providers.iter())
                .filter(|provider| provider.enabled)
                .map(|provider| Login::native(provider));
            let hubs = (place.sources.iter())
                .flat_map(|source| list(&source["accounts"]))
                .map(Login::hub);
            for login in native.chain(hubs) {
                if let (Some(key), Some(workspace)) = (login.key(), login.workspace) {
                    owners.0.entry(key).or_default().insert(workspace);
                }
            }
        }
        owners
    }

    fn key(&self, login: &Login) -> Option<String> {
        let key = login.key()?;
        if let Some(workspace) = &login.workspace {
            return Some(format!("{key}:{workspace}"));
        }
        match self.0.get(&key) {
            None => Some(key),
            Some(known) if known.len() == 1 => Some(format!("{key}:{}", known.first()?)),
            Some(_) => None,
        }
    }

    fn native(&self, place: &Place, provider: &ServerProvider) -> String {
        self.key(&Login::native(provider))
            .unwrap_or_else(|| format!("{}:{}", place.key, provider.instance_id))
    }

    fn hub(&self, place: &Place, source: &Value, account: &Value) -> String {
        self.key(&Login::hub(account))
            .unwrap_or_else(|| hub_account(&hub(place, source), account))
    }
}

fn hub_account(hub: &str, account: &Value) -> String {
    let id = account["id"].as_str().unwrap_or_default();
    match account["workspaceId"].as_str() {
        Some(workspace) => format!("{hub}:{id}:{workspace}"),
        None => format!("{hub}:{id}"),
    }
}

/// `hubIdentity`: only a remote address names the same hub on every machine.
fn hub(place: &Place, source: &Value) -> String {
    let remote = source["endpoint"].as_str().filter(|endpoint| {
        let Some((_, rest)) = endpoint.split_once("://") else {
            return false;
        };
        let authority = rest.split('/').next().unwrap_or_default();
        let host = match authority.split_once(']') {
            Some((host, _)) => host.trim_start_matches('['),
            None => authority.split(':').next().unwrap_or_default(),
        };
        let host = host.trim_end_matches('.').to_lowercase();
        let address = host.parse::<std::net::IpAddr>().map(|ip| ip.to_canonical());
        !host.is_empty()
            && host != "localhost"
            && !host.ends_with(".localhost")
            && !address.is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
    });
    match remote {
        Some(endpoint) => endpoint.to_owned(),
        None => format!(
            "{}:{}",
            place.key,
            source["id"].as_str().unwrap_or_default()
        ),
    }
}

/// `hubAccountName`.
fn hub_name(account: &Value) -> String {
    let id = account["id"].as_str().unwrap_or_default();
    match id
        .len()
        .checked_sub(5)
        .and_then(|at| id.split_at_checked(at))
    {
        Some((name, end)) if end.eq_ignore_ascii_case(".json") => name.to_owned(),
        _ => id.to_owned(),
    }
}

/// A row's freshest account, reset credits and plan so far.
struct Row {
    account: Account,
    credits: Option<Account>,
    hub: Option<Account>,
    plan: Option<Account>,
}

fn fresher(next: &Account, than: Option<&Account>) -> bool {
    than.is_none_or(|than| checked(&next.limits) > checked(&than.limits))
}

impl Row {
    fn add(&mut self, next: Account) {
        self.note(&next);
        let previous = self.account.clone();
        let is_fresher = fresher(&next, Some(&previous));
        let mut places = previous.places.clone();
        for place in &next.places {
            if !places.iter().any(|(key, _)| *key == place.0) {
                places.push(place.clone());
            }
        }
        // A hub's address names the account better than the agent's default instance name.
        let hub_email = [&previous, &next]
            .iter()
            .any(|account| account.places.is_empty() && account.email.is_some());
        let plain = driver_label(&previous.driver).to_lowercase();
        let name = (previous.name.clone().or(next.name.clone()))
            .filter(|name| !hub_email || name.to_lowercase() != plain);
        let winner = if is_fresher { &next } else { &previous };
        let mut limits = winner.limits.clone();
        limits["resetCredits"] = (self.credits.as_ref()).map_or(Value::Null, |account| {
            account.limits["resetCredits"].clone()
        });
        let redeem = match (&self.hub, &self.credits) {
            (Some(hub), _) => hub.redeem.clone(),
            (None, Some(credits)) => credits.redeem.clone(),
            (None, None) => (winner.redeem.clone())
                .or(previous.redeem.clone())
                .or(next.redeem.clone()),
        };
        self.account = Account {
            name,
            plan: (self.plan.as_ref())
                .and_then(|account| account.plan.clone())
                .or(previous.plan.clone())
                .or(next.plan.clone()),
            accent: previous.accent.clone().or(next.accent.clone()),
            source: (previous.source.clone().or(next.source.clone())).filter(|_| places.is_empty()),
            places,
            redeem,
            windows: winner.windows.clone(),
            limits,
            ..previous
        };
    }

    fn note(&mut self, next: &Account) {
        let through_hub =
            (next.redeem.as_ref()).is_some_and(|(_, input)| input["sourceId"].is_string());
        if through_hub && fresher(next, self.hub.as_ref()) {
            self.hub = Some(next.clone());
        }
        if next.limits["resetCredits"].is_object() && fresher(next, self.credits.as_ref()) {
            self.credits = Some(next.clone());
        }
        if next.plan.is_some() && fresher(next, self.plan.as_ref()) {
            self.plan = Some(next.clone());
        }
    }
}

/// `collectLimitAccounts`.
pub fn accounts(places: &[Place]) -> Vec<Account> {
    let owners = Owners::new(places);
    let mut rows: Vec<(String, Row)> = Vec::new();
    let mut add = |key: String, next: Account| match rows.iter_mut().find(|(row, _)| *row == key) {
        Some((_, row)) => row.add(next),
        None => {
            let mut row = Row {
                account: next.clone(),
                credits: None,
                hub: None,
                plan: None,
            };
            row.note(&next);
            rows.push((key, row));
        }
    };
    let windows = |limits: &Value| list(&limits["windows"]).iter().map(Window::new).collect();
    for place in places {
        for (provider, limits) in limited(place) {
            if blocked(limits) {
                continue;
            }
            let input = json!({ "instanceId": provider.instance_id });
            add(
                owners.native(place, provider),
                Account {
                    key: format!("{}:{}", place.key, provider.instance_id),
                    driver: provider.driver.clone(),
                    name: (provider.display_name.as_deref())
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned),
                    email: provider.auth.extra.get("email").and_then(filled),
                    plan: provider.auth.extra.get("label").and_then(filled),
                    accent: provider.extra.get("accentColor").and_then(filled),
                    places: vec![(place.key, place.label.to_owned())],
                    source: None,
                    redeem: Some((place.key, input)),
                    limits: limits.clone(),
                    windows: windows(limits),
                },
            );
        }
    }
    for place in places {
        for source in &place.sources {
            let label = source["label"].as_str().unwrap_or_default();
            let label = if places.len() > 1 {
                format!("{} · {label}", place.label)
            } else {
                label.to_owned()
            };
            for account in list(&source["accounts"]) {
                let limits = &account["usageLimits"];
                if blocked(limits) {
                    continue;
                }
                // An account whose owner is known keeps its own key apart from the others'.
                let hub = match owners.key(&Login::hub(account)) {
                    Some(_) => format!(
                        "{}:{}",
                        place.key,
                        source["id"].as_str().unwrap_or_default()
                    ),
                    None => hub(place, source),
                };
                let email = filled(&account["email"]);
                let credit = &limits["resetCredits"]["nextCreditId"];
                add(
                    owners.hub(place, source, account),
                    Account {
                        key: hub_account(&hub, account),
                        driver: account["driver"].as_str().unwrap_or_default().to_owned(),
                        name: email.is_none().then(|| hub_name(account)),
                        email,
                        plan: filled(&account["plan"]),
                        accent: None,
                        places: Vec::new(),
                        source: Some(label.clone()),
                        redeem: credit.is_string().then(|| {
                            let input = json!({
                                "sourceId": source["id"],
                                "accountId": account["id"],
                                "creditId": credit,
                            });
                            (place.key, input)
                        }),
                        limits: limits.clone(),
                        windows: windows(limits),
                    },
                );
            }
        }
    }
    rows.into_iter().map(|(_, row)| row.account).collect()
}

/// `LimitPoolMember`: an account's place in its pool, and the window it has there.
#[derive(Clone)]
pub struct Member {
    pub account: Account,
    pub window: Option<Window>,
    /// What its reset gives back, of its own allowance.
    pub refill: f64,
}

pub struct Refill {
    /// The member's column.
    pub account: String,
    pub at: i64,
    /// Of the pool.
    pub restores: f64,
}

/// `LimitPoolWindow`.
pub struct Pool {
    pub id: String,
    pub kind: String,
    pub label: String,
    /// Every account of the agent, those without this window too.
    pub columns: Vec<Member>,
    pub left: f64,
    pub pace: Option<Pace>,
    pub refills: Vec<Refill>,
}

/// `LimitPool`.
pub struct Agent {
    pub driver: String,
    pub pools: Vec<Pool>,
}

/// `poolMember`: a spent weekly window blocks the session's, however little of that is used.
fn member(account: &Account, reported: &Window, now: i64) -> Member {
    let spent = (reported.kind == "session")
        .then(|| {
            account.windows.iter().find(|window| {
                window.used >= 100.
                    && match &*account.driver {
                        "claudeAgent" => window.id == "seven_day",
                        "codex" => window.kind == "weekly",
                        _ => false,
                    }
            })
        })
        .flatten();
    let Some(spent) = spent else {
        return Member {
            account: account.clone(),
            window: Some(reported.clone()),
            refill: reported.used,
        };
    };
    let cutoff = now.max(checked(&account.limits).unwrap_or(i64::MAX));
    let ahead = |window: &Window| window.resets_at().filter(|at| *at > cutoff);
    // A stale or missing clock cannot tell when blocked quota is usable again.
    let (resets, refill) = match (ahead(spent), ahead(reported)) {
        (Some(week), Some(session)) if session <= week => (spent.resets.clone(), 100.),
        (Some(_), Some(_)) if reported.used >= 100. => (reported.resets.clone(), 100.),
        (Some(_), Some(_)) => (spent.resets.clone(), 100. - reported.used.clamp(0., 100.)),
        _ => (None, 0.),
    };
    Member {
        account: account.clone(),
        window: Some(Window {
            used: 100.,
            resets,
            minutes: None,
            ..reported.clone()
        }),
        refill,
    }
}

/// `planCapacity`: how much more one plan holds than another.
fn capacity(account: &Account, kind: &str) -> Option<f64> {
    match (&*account.driver, account.plan.as_deref()?, kind) {
        ("codex", "ChatGPT Plus Subscription", "session" | "weekly") => Some(1.),
        ("codex", "ChatGPT Pro 100 Subscription", "session" | "weekly") => Some(5.),
        ("codex", "ChatGPT Pro 200 Subscription", "session" | "weekly") => Some(20.),
        ("claudeAgent", "Pro", "session") => Some(1.),
        ("claudeAgent", "Max", "session") => Some(5.),
        ("claudeAgent", "Ultra", "session") => Some(20.),
        _ => None,
    }
}

/// `collectLimitPools`.
pub fn pools(accounts: Vec<Account>, now: i64) -> Vec<Agent> {
    let mut agents: Vec<(String, Vec<Account>)> = Vec::new();
    for account in accounts {
        match agents
            .iter_mut()
            .find(|(driver, _)| *driver == account.driver)
        {
            Some((_, members)) => members.push(account),
            None => agents.push((account.driver.clone(), vec![account])),
        }
    }
    let agents = agents.into_iter().map(|(driver, mut members)| {
        let first = (members.iter().flat_map(|account| &account.windows))
            .min_by_key(|window| window.order(&driver))
            .map(|window| window.pool(&driver));
        members.sort_by_cached_key(|account| {
            let window = (account.windows.iter())
                .find(|window| Some(window.pool(&driver)) == first)
                .and_then(|window| member(account, window, now).window?.resets_at());
            (
                window.unwrap_or(i64::MAX),
                account.sort_name(),
                account.key.clone(),
            )
        });
        let pools = shown(&driver, pool_windows(&driver, &members, now));
        Agent { driver, pools }
    });
    agents.collect()
}

/// `withOrderedWindows`: an account's own windows, in order and by the names they show.
pub fn ordered(account: &Account, now: i64) -> Vec<Window> {
    let members = std::slice::from_ref(account);
    let pools = shown(&account.driver, pool_windows(&account.driver, members, now));
    let windows = pools.into_iter().filter_map(|pool| {
        let own = &account.windows;
        let reported = own.iter().find(|window| {
            window.id == pool.id || (window.kind == pool.kind && account.driver == "codex")
        });
        Some(Window {
            label: pool.label,
            ..reported?.clone()
        })
    });
    windows.collect()
}

fn pool_windows(driver: &str, accounts: &[Account], now: i64) -> Vec<Pool> {
    let mut pools: Vec<(String, Vec<Member>)> = Vec::new();
    for account in accounts {
        for reported in &account.windows {
            let next = member(account, reported, now);
            let mut key = reported.pool(driver);
            let taken = pools.iter().any(|(pool, members)| {
                *pool == key && members.iter().any(|other| other.account.key == account.key)
            });
            if taken {
                key = format!("{}:{}", reported.kind, reported.id);
            }
            match pools.iter_mut().find(|(pool, _)| *pool == key) {
                Some((_, members)) => members.push(next),
                None => pools.push((key, vec![next])),
            }
        }
    }
    let mut out: Vec<(Window, Pool)> = (pools.into_iter())
        .filter_map(|(key, members)| {
            let first = members.first()?.window.clone()?;
            let id = if driver == "codex" {
                key
            } else {
                first.id.clone()
            };
            Some((first.clone(), pool(id, &first, &members, accounts, now)))
        })
        .collect();
    out.sort_by_cached_key(|(first, _)| first.order(driver));
    out.into_iter().map(|(_, pool)| pool).collect()
}

fn pool(id: String, first: &Window, members: &[Member], accounts: &[Account], now: i64) -> Pool {
    // One unknown plan makes the pool incomparable by plan, so every member counts once.
    let weights: Vec<f64> = (members.iter())
        .map(|member| capacity(&member.account, &first.kind))
        .collect::<Option<_>>()
        .unwrap_or_else(|| vec![1.; members.len()]);
    let whole: f64 = weights.iter().sum();
    let (mut used, mut timed, mut timed_used, mut elapsed) = (0., 0., 0., 0.);
    let mut refills = Vec::new();
    for (member, weight) in members.iter().zip(&weights) {
        let Some(window) = &member.window else {
            continue;
        };
        used += window.used * weight;
        // Only windows with a clock have a pace.
        if let Some(share) = window.elapsed(now) {
            timed += weight;
            timed_used += window.used * weight;
            elapsed += share * weight;
        }
        if let Some(at) = window.resets_at() {
            refills.push(Refill {
                account: member.account.key.clone(),
                at,
                restores: (member.refill * weight / whole).round(),
            });
        }
    }
    refills.sort_by_key(|refill| refill.at);
    let columns = accounts.iter().map(|account| {
        let known = (members.iter().rev()).find(|member| member.account.key == account.key);
        known.cloned().unwrap_or_else(|| Member {
            account: account.clone(),
            window: None,
            refill: 0.,
        })
    });
    // Rounded first to a millionth, which the order of a sum cannot change.
    let used = (used / whole * 1e6).round() / 1e6;
    Pool {
        id,
        kind: first.kind.clone(),
        label: first.label.clone(),
        columns: columns.collect(),
        left: (100. - used.clamp(0., 100.)).round(),
        pace: (timed > 0.).then(|| pace(timed_used / timed, elapsed / timed)),
        refills,
    }
}

/// `CURSOR_USAGE_WINDOWS`.
const CURSOR: [(&str, &str, &str); 3] = [
    (
        "totalPercentUsed",
        "Overall",
        "All usage on your plan this billing cycle.",
    ),
    (
        "autoPercentUsed",
        "Cursor Models",
        "Grok, Composer, and Auto use this allowance.",
    ),
    (
        "apiPercentUsed",
        "Other Models",
        "Usage allowance for third-party models such as Claude, GPT, and Gemini.",
    ),
];

/// `hasDuplicateCursorTotal`: the total only repeats the one allowance there is.
fn repeats_total(pools: &[Pool]) -> bool {
    let find = |id: &str| pools.iter().find(|pool| pool.id == id);
    let (Some(total), Some(auto), 2) = (
        find("totalPercentUsed"),
        find("autoPercentUsed"),
        pools.len(),
    ) else {
        return false;
    };
    let held = |pool: &Pool| {
        pool.columns
            .iter()
            .filter(|column| column.window.is_some())
            .count()
    };
    held(total) == held(auto)
        && total.columns.iter().all(|column| {
            column.window.as_ref().is_none_or(|window| {
                column.account.windows.iter().any(|other| {
                    other.id == auto.id
                        && other.kind == auto.kind
                        && other.used == window.used
                        && other.resets == window.resets
                })
            })
        })
}

/// `displayLimitWindows`.
fn shown(driver: &str, mut pools: Vec<Pool>) -> Vec<Pool> {
    if driver != "cursor" {
        return pools;
    }
    let has = |id: &str| pools.iter().any(|pool| pool.id == id);
    let whole = has("autoPercentUsed") && has("apiPercentUsed");
    let repeats = repeats_total(&pools);
    let single = repeats || (pools.len() == 1 && has("totalPercentUsed"));
    if whole || repeats {
        pools.retain(|pool| pool.id != "totalPercentUsed");
    }
    pools.sort_by_key(|pool| {
        CURSOR
            .iter()
            .position(|(id, ..)| *id == pool.id)
            .unwrap_or(3)
    });
    for pool in &mut pools {
        if let Some((_, label, _)) = CURSOR.iter().find(|(id, ..)| *id == pool.id) {
            // One allowance is the plan's, and needs no name.
            pool.label = if single { "" } else { t(label) }.to_owned();
        }
    }
    pools
}

/// The line under a Cursor allowance that has a name.
pub fn description(driver: &str, pool: &Pool) -> Option<&'static str> {
    let named = driver == "cursor" && !pool.label.is_empty();
    let known = CURSOR.iter().find(|(id, ..)| named && *id == pool.id);
    known.map(|(.., text)| t(text))
}

/// `collectHttpQuotaSources`: its label and accounts.
pub fn quota_sources(places: &[Place]) -> Vec<(String, Vec<Value>)> {
    let mut sources: Vec<(String, &Value, BTreeSet<&str>)> = Vec::new();
    for place in places {
        for source in &place.sources {
            if source["kind"] != "http" || list(&source["quotaAccounts"]).is_empty() {
                continue;
            }
            let key = hub(place, source);
            match sources.iter_mut().find(|(known, ..)| *known == key) {
                Some((_, freshest, labels)) => {
                    labels.insert(place.label);
                    if checked(source) > checked(freshest) {
                        *freshest = source;
                    }
                }
                None => sources.push((key, source, [place.label].into())),
            }
        }
    }
    let sources = sources.into_iter().map(|(_, source, labels)| {
        let label = source["label"].as_str().unwrap_or_default();
        let label = match labels.first() {
            Some(only) if places.len() > 1 && labels.len() == 1 => format!("{only} · {label}"),
            _ => label.to_owned(),
        };
        (label, list(&source["quotaAccounts"]).to_vec())
    });
    sources.collect()
}

/// `collectExternalUsageLinks`: usage that only the vendor's page shows.
pub struct Link {
    pub driver: String,
    pub label: String,
    pub url: String,
    pub message: Option<String>,
    pub accounts: Vec<String>,
}

impl Link {
    pub fn is_chatgpt(&self) -> bool {
        self.url == CHATGPT_USAGE_URL
    }

    pub fn text(&self) -> Option<String> {
        if self.is_chatgpt() {
            return Some(t("T3 Code cannot show limits for ChatGPT connections. View your usage in ChatGPT, or use a Codex CLI subscription login to see limits here.").into());
        }
        self.message.clone()
    }
}

pub fn links(places: &[Place]) -> Vec<Link> {
    let mut links: Vec<Link> = Vec::new();
    for place in places {
        for (provider, limits) in limited(place) {
            let external = &limits["externalUsage"];
            let Some(url) = external["url"].as_str() else {
                continue;
            };
            if provider.auth.status != "authenticated" {
                continue;
            }
            let name = provider.display_name.as_ref();
            let account = tr!(
                "{provider} on {environment}",
                provider = name.unwrap_or(&provider.instance_id),
                environment = place.label
            );
            let message = filled(&limits["unavailable"]["message"]);
            let known =
                (links.iter_mut()).find(|link| link.driver == provider.driver && link.url == url);
            match known {
                Some(link) => {
                    link.message = link.message.take().or(message);
                    if !link.accounts.contains(&account) {
                        link.accounts.push(account);
                    }
                }
                None => links.push(Link {
                    driver: provider.driver.clone(),
                    label: external["label"].as_str().unwrap_or_default().to_owned(),
                    url: url.to_owned(),
                    message,
                    accounts: vec![account],
                }),
            }
        }
    }
    links
}

/// `collectLimitNotices`: why an account has no row.
pub fn notices(places: &[Place]) -> Vec<String> {
    let several = places.len() > 1;
    let subject = |place: &Place, name: &str| {
        if several {
            format!("{} · {name}", place.label)
        } else {
            name.to_owned()
        }
    };
    let mut notices: Vec<String> = Vec::new();
    let mut add = |notice: String| {
        if !notices.contains(&notice) {
            notices.push(notice);
        }
    };
    // A failed read through a hub needs no notice where another report shows the account.
    let owners = Owners::new(places);
    let mut rows: HashSet<String> = HashSet::new();
    for place in places {
        for (provider, limits) in limited(place) {
            if !blocked(limits) {
                rows.insert(owners.native(place, provider));
            }
        }
        for source in &place.sources {
            for account in list(&source["accounts"]) {
                if !blocked(&account["usageLimits"]) {
                    rows.insert(owners.hub(place, source, account));
                }
            }
        }
    }
    for place in places {
        for (provider, limits) in limited(place) {
            let unavailable = &limits["unavailable"];
            // Unsupported on its own means that the account has no limits.
            if unavailable["reason"] == "unsupported"
                && (filled(&unavailable["message"]).is_none()
                    || limits["externalUsage"].is_object())
            {
                continue;
            }
            if let Some(notice) = notice(limits) {
                let name = provider.display_name.as_deref().map(str::trim);
                let name = name
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&provider.driver);
                add(format!("{}: {notice}", subject(place, name)));
            }
        }
        for source in &place.sources {
            let name = subject(place, source["label"].as_str().unwrap_or_default());
            let accounts = list(&source["accounts"]);
            let unread: Vec<&str> = (list(&source["unreadProviders"]).iter())
                .filter_map(Value::as_str)
                .collect();
            let read = if source["kind"] == "http" {
                list(&source["quotaAccounts"]).len()
            } else {
                accounts.len()
            };
            if let Some(error) = source["error"].as_str() {
                add(format!("{name}: {error}"));
            } else if accounts.is_empty() && !unread.is_empty() {
                add(tr!(
                    "{source}: No Codex, Claude, or Grok accounts. Skipped {providers}.",
                    source = name,
                    providers = unread.join(", ")
                ));
            } else if read == 0 {
                add(tr!("{source}: No accounts reported.", source = name));
            }
            for account in accounts {
                let limits = &account["usageLimits"];
                if limits["unavailable"]["reason"] == "probeFailed"
                    && rows.insert(owners.hub(place, source, account))
                    && let Some(notice) = notice(limits)
                {
                    let account = filled(&account["email"]).unwrap_or_else(|| hub_name(account));
                    add(format!("{name} · {account}: {notice}"));
                }
            }
        }
    }
    notices
}

/// `ResetCreditChoice`.
#[derive(Clone)]
pub struct Credit {
    pub summary: String,
    pub action: &'static str,
    pub description: String,
    pub count: u64,
    pub input: Value,
}

/// `resetCreditChoices`, in the popover's short form.
pub fn credits(credits: &Value, input: &Value, now: i64) -> Vec<Credit> {
    let expires = |at: &Value| Some(duration(time::parse_iso_ms(at.as_str()?)? - now));
    let count = credits["availableCount"].as_u64().unwrap_or_default();
    if let (Some(options), true) = (
        credits["options"].as_array(),
        input["instanceId"].is_string(),
    ) {
        let choice = |option: &Value| {
            let count = option["availableCount"].as_u64().unwrap_or_default();
            let label = option["label"].as_str().unwrap_or_default();
            let summary = match expires(&option["expiresAt"]) {
                Some(expires) => tr!(
                    "{label} · {count} left · expires in {expires}",
                    label,
                    count,
                    expires
                ),
                None => tr!("{label} · {count} left", label, count),
            };
            let mut input = input.clone();
            input["creditId"] = option["creditId"].clone();
            let about = option["description"].as_str().unwrap_or_default();
            Credit {
                summary,
                action: t("Use"),
                description: tr!(
                    "{label}: {description} This cannot be undone.",
                    label,
                    description = about
                ),
                count,
                input,
            }
        };
        return options.iter().map(choice).collect();
    }
    let summary = match expires(&credits["nextExpiresAt"]) {
        _ if count == 0 => t("No reset credits banked").to_owned(),
        Some(expires) => tr!("{count} banked · expires in {expires}", count, expires),
        None => tr!("{count} banked", count),
    };
    vec![Credit {
        summary,
        action: t("Use reset"),
        description: t("This redeems one credit on your account and clears the current rate-limit windows. It cannot be undone.").into(),
        count,
        input: input.clone(),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, email: &str, plan: &str, limits: Value) -> ServerProvider {
        serde_json::from_value(json!({
            "instanceId": id, "driver": "codex", "enabled": true, "installed": true,
            "version": null, "status": "ready", "checkedAt": "2026-01-01T00:00:00Z",
            "auth": { "status": "authenticated", "email": email, "label": plan },
            "models": [], "usageLimits": limits,
        }))
        .unwrap()
    }

    fn limits(at: &str, session: f64, weekly: f64) -> Value {
        json!({ "checkedAt": at, "windows": [
            { "id": "primary", "kind": "session", "label": "Session", "usedPercent": session,
              "resetsAt": "2026-01-01T03:00:00Z", "windowDurationMins": 300 },
            { "id": "secondary", "kind": "weekly", "label": "Weekly", "usedPercent": weekly,
              "resetsAt": "2026-01-03T00:00:00Z", "windowDurationMins": 10080 },
        ]})
    }

    #[test]
    fn accounts_are_pooled_by_what_their_plans_hold() {
        let now = time::parse_iso_ms("2026-01-01T00:30:00Z").unwrap();
        let (plus, pro) = ("ChatGPT Plus Subscription", "ChatGPT Pro 100 Subscription");
        let old = provider(
            "codex",
            "a@x.io",
            plus,
            limits("2026-01-01T00:00:00Z", 10., 10.),
        );
        let new = provider(
            "codex",
            "A@x.io",
            plus,
            limits("2026-01-01T00:20:00Z", 20., 100.),
        );
        let other = provider(
            "work",
            "b@x.io",
            pro,
            limits("2026-01-01T00:20:00Z", 50., 40.),
        );
        let place = |key, label, providers| Place {
            key,
            label,
            providers,
            sources: Vec::new(),
        };
        let places = [
            place(1, "One", vec![&old]),
            place(2, "Two", vec![&new, &other]),
        ];
        let accounts = accounts(&places);
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].places.len(), 2);
        let agents = pools(accounts, now);
        let [session, weekly] = &agents[0].pools[..] else {
            panic!("two windows");
        };
        // The spent week blocks the first account's session: (100 + 5 * 50) / 6 used.
        assert_eq!((session.left, weekly.left), (42., 50.));
        assert_eq!(session.refills.len(), 2);
        assert_eq!(session.refills[1].restores, 17.);
        // A window without its pace: only the other account's clock counts.
        assert!(session.pace == Some(Pace::On));
    }
}
