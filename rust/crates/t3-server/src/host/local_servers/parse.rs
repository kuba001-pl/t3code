//! Pure parts of `preview/PortScanner.ts`: the listed server shape, configured URL
//! normalization and projection, and the `/proc`, `lsof` and `ps` readers.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use url::Url;

pub const AGENT_THREAD_ENV: &str = "T3CODE_THREAD_ID";
pub const CONFIGURED_LOCAL_SERVER_URLS_MAX_ITEMS: usize = 32;
pub const PREVIEW_URL_MAX_LENGTH: usize = 2_048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terminal {
    pub thread_id: String,
    pub terminal_id: String,
}

/// `DiscoveredLocalServer`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub url: String,
    pub process_name: Option<String>,
    pub pid: Option<u32>,
    pub terminal: Option<Terminal>,
    /// `None` leaves the key out, as a configured URL with no listener behind it does.
    pub agent: Option<Option<String>>,
}

/// `Pick<DiscoveredLocalServer, "terminal" | "agent">`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Owner {
    pub terminal: Option<Terminal>,
    pub agent: Option<String>,
}

impl Server {
    pub fn listener(port: u16, process_name: Option<String>, pid: Option<u32>) -> Self {
        Self {
            host: "localhost".into(),
            port,
            url: format!("http://localhost:{port}"),
            process_name,
            pid,
            terminal: None,
            agent: Some(None),
        }
    }

    pub fn owned_by(mut self, owner: Option<&Owner>) -> Self {
        let owner = owner.cloned().unwrap_or_default();
        self.terminal = owner.terminal;
        self.agent = Some(owner.agent);
        self
    }

    pub fn is_owned(&self) -> bool {
        self.terminal.is_some() || matches!(self.agent, Some(Some(_)))
    }

    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("host".into(), json!(self.host));
        out.insert("port".into(), json!(self.port));
        out.insert("url".into(), json!(self.url));
        out.insert("processName".into(), json!(self.process_name));
        out.insert("pid".into(), json!(self.pid));
        out.insert(
            "terminal".into(),
            self.terminal.as_ref().map_or(Value::Null, |terminal| {
                json!({"threadId": terminal.thread_id, "terminalId": terminal.terminal_id})
            }),
        );
        if let Some(agent) = &self.agent {
            out.insert(
                "agent".into(),
                agent
                    .as_ref()
                    .map_or(Value::Null, |thread_id| json!({"threadId": thread_id})),
            );
        }
        Value::Object(out)
    }
}

/// `serversEqual`: an absent agent and a null one compare equal.
pub fn servers_equal(left: &[Server], right: &[Server]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(a, b)| {
            a.host == b.host
                && a.port == b.port
                && a.url == b.url
                && a.process_name == b.process_name
                && a.pid == b.pid
                && a.terminal == b.terminal
                && a.agent.clone().flatten() == b.agent.clone().flatten()
        })
}

/// JS `String.prototype.trim`.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `Number.parseInt(text, 10)`: leading digits after optional whitespace and sign.
pub fn js_parse_int(text: &str) -> Option<i64> {
    let text = js_trim(text);
    let (sign, rest) = match text.as_bytes().first() {
        Some(b'-') => (-1, &text[1..]),
        Some(b'+') => (1, &text[1..]),
        _ => (1, text),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<i64>().ok().map(|value| sign * value)
}

/// `Number(text)` for the integer columns these readers split out.
fn js_number_int(text: &str) -> Option<i64> {
    let text = js_trim(text);
    if text.is_empty() {
        return Some(0);
    }
    text.parse::<i64>().ok()
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(
        host,
        "localhost" | "127.0.0.1" | "0.0.0.0" | "::1" | "[::1]"
    )
}

fn is_lsof_local_host(host: &str) -> bool {
    is_loopback_host(host) || matches!(host, "*" | "[::]")
}

pub fn local_server_key(host: &str, port: u16) -> String {
    if is_loopback_host(host) {
        format!("loopback:{port}")
    } else {
        format!("{}:{port}", host.to_lowercase())
    }
}

fn hostname(url: &Url) -> &str {
    url.host_str().unwrap_or_default()
}

fn parse_configured_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    is_loopback_host(hostname(&url)).then_some(url)
}

pub fn url_port(url: &Url) -> u16 {
    url.port()
        .unwrap_or(if url.scheme() == "http" { 80 } else { 443 })
}

/// `webProbeCacheKey`: the URL without its fragment.
pub fn web_probe_cache_key(raw: &str) -> String {
    let mut url = Url::parse(raw).expect("normalized configured url");
    url.set_fragment(None);
    url.to_string()
}

/// `normalizeConfiguredUrls`.
pub fn normalize_configured_urls(urls: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    urls.iter()
        .take(CONFIGURED_LOCAL_SERVER_URLS_MAX_ITEMS)
        .filter(|raw| utf16_len(raw) <= PREVIEW_URL_MAX_LENGTH)
        .filter_map(|raw| parse_configured_url(raw))
        .filter(|url| url.as_str().len() <= PREVIEW_URL_MAX_LENGTH)
        .map(|mut url| {
            if hostname(&url) == "0.0.0.0" {
                let _ = url.set_host(Some("localhost"));
            }
            url.to_string()
        })
        .filter(|url| url.len() <= PREVIEW_URL_MAX_LENGTH)
        .filter(|url| seen.insert(url.clone()))
        .collect()
}

/// `WebProbeSnapshot`: owned listeners, and each configured resource that answered as a page.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub discovered: Vec<Server>,
    pub configured: HashMap<String, Server>,
}

/// `projectWebProbeSnapshot`: one caller's view, configured URLs first, sorted by port.
pub fn project(snapshot: &Snapshot, configured_urls: &[String]) -> Vec<Server> {
    let mut visible: Vec<(String, Server)> = Vec::new();
    let mut first_configured: HashMap<String, String> = HashMap::new();
    let has = |visible: &[(String, Server)], key: &str| visible.iter().any(|(k, _)| k == key);
    for raw in normalize_configured_urls(configured_urls) {
        let url = Url::parse(&raw).expect("normalized configured url");
        let key = local_server_key(hostname(&url), url_port(&url));
        first_configured
            .entry(key.clone())
            .or_insert_with(|| raw.clone());
        if has(&visible, &key) {
            continue;
        }
        if let Some(configured) = snapshot.configured.get(&web_probe_cache_key(&raw)) {
            visible.push((
                key,
                Server {
                    url: raw.clone(),
                    ..configured.clone()
                },
            ));
        }
    }
    // An owned listener whose configured check failed still opens at this caller's configured URL.
    for server in &snapshot.discovered {
        let key = local_server_key(&server.host, server.port);
        if has(&visible, &key) {
            continue;
        }
        let server = match first_configured.get(&key) {
            Some(url) => Server {
                url: url.clone(),
                ..server.clone()
            },
            None => server.clone(),
        };
        visible.push((key, server));
    }
    let mut servers: Vec<Server> = visible.into_iter().map(|(_, server)| server).collect();
    servers.sort_by_key(|server| server.port);
    servers
}

// ---- /proc ----

/// Each 32-bit word of the hex address is little-endian.
fn proc_local_address(hex: &str) -> bool {
    match hex.len() {
        8 => hex == "00000000" || hex == "0100007F",
        32 => {
            hex == "0".repeat(32)
                || hex == format!("{}01000000", "0".repeat(24))
                || (hex.starts_with(&format!("{}FFFF0000", "0".repeat(16)))
                    && proc_local_address(&hex[24..]))
        }
        _ => false,
    }
}

/// `parseProcNetTcp`: loopback and wildcard listeners as `(port, inode)`, in table order.
pub fn parse_proc_net_tcp(raw: &str) -> Vec<(u16, String)> {
    let mut listeners = Vec::new();
    for line in raw.split('\n').skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let mut address = fields.get(1).map(|f| f.split(':')).into_iter().flatten();
        let (Some(address), Some(port_hex)) = (address.next(), address.next()) else {
            continue;
        };
        if fields.get(3) != Some(&"0A") || address.is_empty() || port_hex.is_empty() {
            continue;
        }
        if !proc_local_address(&address.to_uppercase()) {
            continue;
        }
        let Ok(port) = u32::from_str_radix(port_hex, 16) else {
            continue;
        };
        let Some(inode) = fields.get(9).filter(|inode| !inode.is_empty()) else {
            continue;
        };
        if port == 0 || port >= 65_536 {
            continue;
        }
        listeners.push((port as u16, (*inode).to_owned()));
    }
    listeners
}

pub fn proc_tables_have_header(table: &str) -> bool {
    static HEADER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*sl\s+local_address\s+(?:rem|remote)_address\s+st\s").expect("regex")
    });
    HEADER.is_match(table)
}

/// `/proc/<pid>/stat`: parent pid and process group; the command field can hold spaces.
pub fn parse_proc_stat(raw: &str) -> Option<(i64, i64)> {
    let tail = &raw[raw.rfind(')').map_or(0, |at| at + 1)..];
    let parts: Vec<&str> = js_trim(tail).split(' ').collect();
    Some((js_number_int(parts.get(1)?)?, js_number_int(parts.get(2)?)?))
}

/// `/proc/<pid>/environ`: the agent thread, NUL-separated.
pub fn parse_proc_environ_thread(raw: &str) -> Option<String> {
    let prefix = format!("{AGENT_THREAD_ENV}=");
    let value = raw.split('\0').find(|entry| entry.starts_with(&prefix))?;
    let value = js_trim(&value[prefix.len()..]);
    (!value.is_empty()).then(|| value.to_owned())
}

/// The agent command a process belongs to: Codex names each command it starts
/// (`CODEX_COMMAND_ITEM_ENV`).
pub fn command_name<'a>(mut environment: impl Iterator<Item = &'a str>) -> Option<String> {
    environment
        .find_map(|entry| entry.strip_prefix("CODEX_TOOL_CALL_ID="))
        .map(js_trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// A browser an agent's tool drives listens only for DevTools, which is not a page to preview.
pub fn has_devtools_port_argument(command_line: &str) -> bool {
    static DEVTOOLS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:^|[\s\x00])--remote-debugging-port=").expect("regex"));
    DEVTOOLS.is_match(command_line)
}

// ---- lsof ----

fn parse_port_from_lsof_name(name: &str) -> Option<u16> {
    let trimmed = js_trim(name.split(' ').next().unwrap_or_default());
    let colon = trimmed.rfind(':')?;
    if !is_lsof_local_host(&trimmed[..colon]) {
        return None;
    }
    let port = js_parse_int(&trimmed[colon + 1..])?;
    (port > 0 && port < 65_536).then_some(port as u16)
}

fn lsof_pid(value: &str) -> Option<u32> {
    js_parse_int(value)
        .filter(|pid| *pid > 0)
        .and_then(|pid| u32::try_from(pid).ok())
}

/// `parseLsofOutput` for `lsof -F pcn`.
pub fn parse_lsof_output(raw: &str, owners: &HashMap<u32, Owner>) -> Vec<Server> {
    let mut seen: Vec<Server> = Vec::new();
    let mut pid: Option<u32> = None;
    let mut process_name: Option<String> = None;
    for line in raw.split('\n') {
        let Some(tag) = line.chars().next() else {
            continue;
        };
        let value = &line[tag.len_utf8()..];
        match tag {
            'p' => {
                pid = lsof_pid(value);
                process_name = None;
            }
            'c' => {
                let name = js_trim(value);
                process_name = (!name.is_empty()).then(|| name.to_owned());
            }
            'n' => {
                let Some(port) = parse_port_from_lsof_name(value) else {
                    continue;
                };
                let owner = pid.and_then(|pid| owners.get(&pid));
                if let Some(existing) = seen.iter_mut().find(|server| server.port == port) {
                    if owner.is_none() {
                        *existing = existing.clone().owned_by(None);
                    }
                    continue;
                }
                seen.push(Server::listener(port, process_name.clone(), pid).owned_by(owner));
            }
            _ => {}
        }
    }
    seen.sort_by_key(|server| server.port);
    seen
}

/// Processes holding a loopback or wildcard listener in `lsof -F pcn` output.
pub fn lsof_process_ids(raw: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    let mut pid = None;
    for line in raw.split('\n') {
        if let Some(value) = line.strip_prefix('p') {
            pid = lsof_pid(value);
        } else if let (Some(name), Some(current)) = (line.strip_prefix('n'), pid)
            && parse_port_from_lsof_name(name).is_some()
            && !pids.contains(&current)
        {
            pids.push(current);
        }
    }
    pids
}

// ---- ps (macOS) ----

pub struct PsRow {
    pub parent: i64,
    pub group: i64,
    pub thread_id: Option<String>,
}

/// `ps -E -o pid=,ppid=,pgid=,command=`: the launch environment follows argv with spaces.
pub fn parse_ps_environment_rows(raw: &str) -> Vec<(u32, PsRow)> {
    static ROW: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(\d+)\s+(\d+)\s+(\d+)\s(.*)$").expect("regex"));
    static ASSIGNMENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"(?:^|\s){AGENT_THREAD_ENV}=(\S+)")).expect("regex"));
    let mut rows: Vec<(u32, PsRow)> = Vec::new();
    for line in raw.split('\n') {
        let Some(captures) = ROW.captures(line) else {
            continue;
        };
        let number = |at: usize| captures[at].parse::<i64>().unwrap_or_default();
        let command = &captures[4];
        let thread_id = ASSIGNMENT
            .captures(command)
            .map(|assignment| assignment[1].to_owned())
            .filter(|_| !has_devtools_port_argument(command));
        let pid = number(1) as u32;
        let row = PsRow {
            parent: number(2),
            group: number(3),
            thread_id,
        };
        match rows.iter_mut().find(|(existing, _)| *existing == pid) {
            Some(existing) => existing.1 = row,
            None => rows.push((pid, row)),
        }
    }
    rows
}

pub fn parse_ps_parents(raw: &str) -> HashMap<i64, i64> {
    static ROW: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(\d+)\s+(\d+)\s*$").expect("regex"));
    raw.split('\n')
        .filter_map(|line| ROW.captures(line))
        .filter_map(|c| Some((c[1].parse().ok()?, c[2].parse().ok()?)))
        .collect()
}

/// Ports the WHATWG fetch standard refuses to connect to, so `fetch` reports them unreachable.
pub fn is_fetch_bad_port(port: u16) -> bool {
    const BAD: &[u16] = &[
        1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
        102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389,
        427, 465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636,
        989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665,
        6666, 6667, 6668, 6669, 6679, 6697, 10080,
    ];
    BAD.contains(&port)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn normalizes_configured_urls_like_whatwg() {
        assert_eq!(
            normalize_configured_urls(&strings(&[
                "http://0.0.0.0:3000",
                "http://localhost:3000/",
                "HTTP://LOCALHOST:3000/#x",
                "http://127.1:80/a",
                "https://[::1]:443/",
                "http://example.com/",
                "ftp://localhost/",
                "not a url",
            ])),
            strings(&[
                "http://localhost:3000/",
                "http://localhost:3000/#x",
                "http://127.0.0.1/a",
                "https://[::1]/",
            ])
        );
        assert_eq!(
            web_probe_cache_key("http://localhost:3000/#x"),
            "http://localhost:3000/"
        );
        let url = Url::parse("https://[::1]/").unwrap();
        assert_eq!(
            local_server_key(hostname(&url), url_port(&url)),
            "loopback:443"
        );
    }

    #[test]
    fn parses_proc_net_tables() {
        let v4 = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 111 1\n   1: 0A00000F:0BB9 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 112 1\n   2: 00000000:1F90 00000000:0000 01 00000000:00000000 00:00000000 00000000  1000        0 113 1\n";
        assert!(proc_tables_have_header(v4));
        assert_eq!(parse_proc_net_tcp(v4), vec![(3000, "111".to_owned())]);
        let v6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0000000000000000FFFF00000100007F:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 211 1\n   1: 00000000000000000000000001000000:1F91 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 212 1\n";
        assert_eq!(
            parse_proc_net_tcp(v6),
            vec![(8080, "211".to_owned()), (8081, "212".to_owned())]
        );
    }

    #[test]
    fn parses_proc_stat_environ_and_devtools() {
        assert_eq!(
            parse_proc_stat("42 (my (odd) cmd) S 7 42 42 0"),
            Some((7, 42))
        );
        assert_eq!(
            parse_proc_environ_thread("A=1\0T3CODE_THREAD_ID= t1 \0B=2"),
            Some("t1".to_owned())
        );
        assert_eq!(parse_proc_environ_thread("T3CODE_THREAD_ID=\0"), None);
        assert!(has_devtools_port_argument(
            "chrome\0--remote-debugging-port=9222"
        ));
        assert!(!has_devtools_port_argument("x--remote-debugging-port=1"));
    }

    #[test]
    fn parses_lsof_and_marks_shared_ports_unowned() {
        let raw = "p10\ncnode\nn127.0.0.1:3000\nn[::1]:3000\np11\ncpython\nn*:3000\nn10.0.0.2:4000\nn*:5000\n";
        let owners = HashMap::from([(
            10,
            Owner {
                terminal: None,
                agent: Some("t1".into()),
            },
        )]);
        let servers = parse_lsof_output(raw, &owners);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].port, 3000);
        assert_eq!(servers[0].pid, Some(10));
        assert_eq!(servers[0].agent, Some(None));
        assert_eq!(servers[1].process_name.as_deref(), Some("python"));
        assert_eq!(lsof_process_ids(raw), vec![10, 11]);
    }

    #[test]
    fn projects_configured_urls_before_owned_listeners() {
        let owned = Server::listener(3000, Some("node".into()), Some(10)).owned_by(Some(&Owner {
            terminal: None,
            agent: Some("t1".into()),
        }));
        let configured = Server {
            host: "127.0.0.1".into(),
            port: 4000,
            url: "http://127.0.0.1:4000/".into(),
            process_name: None,
            pid: None,
            terminal: None,
            agent: None,
        };
        let snapshot = Snapshot {
            discovered: vec![owned],
            configured: HashMap::from([("http://127.0.0.1:4000/".to_owned(), configured)]),
        };
        let urls = strings(&["http://127.0.0.1:4000/#a", "http://localhost:3000/app"]);
        let servers = project(&snapshot, &urls);
        assert_eq!(servers[0].url, "http://localhost:3000/app");
        assert_eq!(servers[1].url, "http://127.0.0.1:4000/#a");
        assert_eq!(
            servers[1].to_json().to_string(),
            r#"{"host":"127.0.0.1","port":4000,"url":"http://127.0.0.1:4000/#a","processName":null,"pid":null,"terminal":null}"#
        );
        let mut renamed = servers.clone();
        renamed[1].agent = Some(None);
        assert!(servers_equal(&servers, &renamed));
        renamed[0].pid = Some(11);
        assert!(!servers_equal(&servers, &renamed));
    }
}
