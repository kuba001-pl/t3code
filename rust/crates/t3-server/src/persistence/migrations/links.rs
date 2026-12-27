//! Migrations 50 and 64: a thread's one linked pull request becomes a list. What a link's address
//! means is kept here as those migrations shipped it (`legacyThreadPullRequestKey.ts`), apart from
//! the server's own rules, which go on changing.

use regex::Regex;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use url::Url;

use super::{failed, pages};

struct Key {
    host: String,
    repository: String,
}

struct Parsed {
    host: String,
    /// The host with its port, where a forge may have one.
    authority: Option<String>,
    repository: String,
    number: u64,
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is valid")
}

fn canonical(key: &str) -> String {
    let ssh =
        regex(r"^(?:ssh\.dev\.azure\.com|vs-ssh\.visualstudio\.com)/v3/([^/]+)/([^/]+)/([^/]+)$");
    let key = ssh.replace(key, "dev.azure.com/$1/$2/_git/$3");
    let old = regex(r"^([^.]+)\.visualstudio\.com/(?:defaultcollection/)?([^/]+)/_git/([^/]+)$");
    old.replace(&key, "dev.azure.com/$1/$2/_git/$3")
        .into_owned()
}

fn is_host_of(host: &str, apex: &str, label: &str) -> bool {
    host == apex || host.ends_with(&format!(".{apex}")) || host.split('.').any(|part| part == label)
}

fn authority(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_lowercase();
    url.port()
        .map_or_else(|| host.clone(), |port| format!("{host}:{port}"))
}

/// `Some(None)`: the address has this form, but names no pull request.
fn claim(url: &Url, pattern: &str) -> Option<Option<Parsed>> {
    let found = regex(pattern).captures(url.path())?;
    let number = found[2].parse::<u64>().ok();
    let number = number.filter(|number| (1..=9_007_199_254_740_991).contains(number));
    Some(number.map(|number| Parsed {
        host: url.host_str().unwrap_or_default().to_lowercase(),
        authority: None,
        repository: found[1].to_lowercase(),
        number,
    }))
}

fn parse(url: &str) -> Option<Parsed> {
    let url = Url::parse(url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))?;
    let host = url.host_str()?.to_lowercase();
    if matches!(host.as_str(), "git.cafe" | "staging.git.cafe") {
        if let Some(link) = claim(&url, r"^/([^/]+/[^/]+)/pulls?/([0-9]+)(?:/|$)") {
            return link;
        }
    } else {
        if is_host_of(&host, "github.com", "github")
            && let Some(link) = claim(&url, r"^/([^/]+/[^/]+)/pull/([0-9]+)(?:/|$)")
        {
            return link;
        }
        if let Some(link) = claim(&url, r"^/([^/]+(?:/[^/]+)+)/pulls/([0-9]+)(?:/|$)") {
            return link.map(|link| Parsed {
                authority: Some(authority(&url)),
                ..link
            });
        }
        let gitlab = r"^/([^/]+(?:/[^/]+)+)/-/merge_requests/([0-9]+)(?:/|$)";
        if let Some(link) = claim(&url, gitlab) {
            return link;
        }
        if is_host_of(&host, "bitbucket.org", "bitbucket")
            && let Some(link) = claim(&url, r"^/([^/]+/[^/]+)/pull-requests/([0-9]+)(?:/|$)")
        {
            return link;
        }
    }
    let azure = claim(
        &url,
        r"^/((?:[^/]+/)*_git/[^/]+)/pullrequest/([0-9]+)(?:/|$)",
    );
    azure.flatten().map(|link| Parsed {
        authority: url.port().map(|_| authority(&url)),
        ..link
    })
}

fn key(repository: &str, number: u64, url: &str) -> Key {
    if let Some(parsed) = parse(url).filter(|parsed| parsed.number == number) {
        let known = canonical(&format!("{}/{}", parsed.host, parsed.repository));
        if parsed.authority.is_some() || known.starts_with("dev.azure.com/") {
            let host = parsed.authority.as_ref().unwrap_or(&parsed.host);
            let key = canonical(&format!("{host}/{}", parsed.repository));
            let (host, repository) = key.split_once('/').unwrap_or((&key, ""));
            return Key {
                host: host.to_owned(),
                repository: repository.to_owned(),
            };
        }
    }
    let host = Url::parse(url).ok();
    let host = host.and_then(|url| Some(url.host_str()?.trim().to_lowercase()));
    Key {
        host: (host.filter(|host| !host.is_empty())).unwrap_or_else(|| "unknown".into()),
        repository: repository.trim().to_lowercase(),
    }
}

/// Its repository, number and address, when all three are usable.
fn linked(link: &Value) -> Option<(&str, u64, &str)> {
    let text = |name: &str| link[name].as_str().filter(|text| !text.trim().is_empty());
    let number = link["number"].as_f64();
    let number = number.filter(|number| number.fract() == 0.0 && *number >= 1.0)?;
    Some((text("repository")?, number as u64, text("url")?))
}

/// Migration 50.
pub(super) fn fill_table(connection: &Connection) -> rusqlite::Result<()> {
    let rows: Vec<(String, String, String)> = connection
        .prepare(
            "SELECT thread_id, updated_at, linked_pull_request_json FROM projection_threads
             WHERE linked_pull_request_json IS NOT NULL",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (thread, updated_at, link) in rows {
        let link: Value = serde_json::from_str(&link).unwrap_or_default();
        let Some((repository, number, url)) = linked(&link) else {
            continue;
        };
        let key = key(repository, number, url);
        connection.execute(
            "INSERT OR IGNORE INTO projection_thread_pull_requests (thread_id, host, repository,
               number, url, source, linked_at, snapshot_json, stack_json)
             VALUES (?1, ?2, ?3, ?4, ?5, 'manual', ?6, NULL, NULL)",
            params![
                thread,
                key.host,
                key.repository,
                number as i64,
                url,
                updated_at
            ],
        )?;
    }
    Ok(())
}

fn links_json(link: &str, linked_at: &str) -> rusqlite::Result<String> {
    let link: Value = serde_json::from_str(link).map_err(|error| failed(error.to_string()))?;
    let named = link["projectId"].as_str().map_or("", str::trim);
    let Some((repository, number, url)) = linked(&link).filter(|_| !named.is_empty()) else {
        return Err(failed(format!("{link} is not a linked pull request")));
    };
    let url = url.trim();
    let key = key(repository, number, url);
    Ok(json!([{
        "host": key.host,
        "repository": key.repository,
        "number": number,
        "url": url,
        "source": "manual",
        "linkedAt": linked_at,
        "snapshot": null,
        "stack": null,
    }])
    .to_string())
}

/// Migration 64: the threads of V2, and the events they are made from.
pub(super) fn canonicalize(connection: &Connection) -> rusqlite::Result<()> {
    pages(
        connection,
        "SELECT thread_id, json_extract(payload_json, '$.linkedPullRequest'), updated_at
         FROM orchestration_v2_projection_threads
         WHERE thread_id > ?1 AND json_valid(payload_json)
           AND json_type(payload_json, '$.pullRequests') IS NULL
           AND json_type(payload_json, '$.linkedPullRequest') = 'object'
         ORDER BY thread_id LIMIT ?2",
        500,
        String::new(),
        |row| {
            Ok((
                row.get(0)?,
                (row.get::<_, String>(1)?, row.get::<_, String>(2)?),
            ))
        },
        |thread, (link, updated_at)| {
            connection
                .prepare_cached(
                    "UPDATE orchestration_v2_projection_threads
                     SET payload_json = json_set(payload_json, '$.pullRequests', json(?2))
                     WHERE thread_id = ?1",
                )?
                .execute((thread, links_json(&link, &updated_at)?))
                .map(drop)
        },
    )?;
    pages(
        connection,
        "SELECT sequence, json_extract(payload_json, '$.linkedPullRequest'),
           json_extract(payload_json, '$.updatedAt')
         FROM orchestration_events
         WHERE sequence > ?1 AND application_event_version = 2 AND aggregate_kind = 'thread'
           AND event_type LIKE 'thread.%' AND json_valid(payload_json)
           AND json_type(payload_json, '$.pullRequests') IS NULL
           AND json_type(payload_json, '$.linkedPullRequest') = 'object'
         ORDER BY sequence LIMIT ?2",
        500,
        0_i64,
        |row| {
            Ok((
                row.get(0)?,
                (row.get::<_, String>(1)?, row.get::<_, String>(2)?),
            ))
        },
        |sequence, (link, updated_at)| {
            connection
                .prepare_cached(
                    "UPDATE orchestration_events
                     SET payload_json = json_set(payload_json, '$.pullRequests', json(?2))
                     WHERE sequence = ?1",
                )?
                .execute((sequence, links_json(&link, &updated_at)?))
                .map(drop)
        },
    )
}
