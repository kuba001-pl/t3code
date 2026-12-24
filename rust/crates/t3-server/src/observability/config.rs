//! Where telemetry goes, as `cli/config.ts` and `otelEnvironment.ts` resolve it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::ConfigError;
use crate::settings_redaction::redact_url;

const TRUE: [&str; 5] = ["true", "yes", "on", "1", "y"];
const FALSE: [&str; 5] = ["false", "no", "off", "0", "n"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Json,
    Protobuf,
}

/// The URL one signal is exported to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    pub source: &'static str,
    /// The environment variable that set it, for `source` "environment".
    pub variable: Option<String>,
    pub protocol: Protocol,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observability {
    pub traces: Option<Endpoint>,
    pub metrics: Option<Endpoint>,
    pub logs: Option<Endpoint>,
    pub trace_path: PathBuf,
    pub trace_max_bytes: u64,
    pub trace_max_files: u32,
    pub trace_batch_window: Duration,
    /// Whether bookkeeping spans are sampled (`sampleRoutineSpans`).
    pub sample_routine_spans: bool,
    pub warnings: Vec<String>,
}

/// Reads environment variables; an empty one counts as unset, as in Effect's `fromEnv`.
struct Env<'a>(&'a dyn Fn(&str) -> Option<String>);

impl Env<'_> {
    fn raw(&self, name: &str) -> Option<String> {
        (self.0)(name).filter(|value| !value.is_empty())
    }

    fn trimmed(&self, name: &str) -> Option<String> {
        let value = self.raw(name)?;
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    fn integer(&self, name: &str, default: i64) -> Result<i64, ConfigError> {
        self.raw(name).map_or(Ok(default), |value| {
            crate::cli::values::integer(&value).map_err(|expected| ConfigError::Variable {
                name: name.to_owned(),
                expected: expected.to_owned(),
            })
        })
    }

    fn boolean(&self, name: &str, default: bool) -> Result<bool, ConfigError> {
        self.raw(name).map_or(Ok(default), |value| {
            crate::config::boolean(&value).map_err(|expected| ConfigError::Variable {
                name: name.to_owned(),
                expected,
            })
        })
    }
}

/// `OtlpHeadersFromString`: `key=value` pairs whose values are percent-encoded.
fn parse_headers(text: &str) -> Option<Vec<(String, String)>> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for pair in text.split(',').filter(|pair| !pair.trim().is_empty()) {
        let (key, value) = pair.split_once('=')?;
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        let value = decode_uri_component(value.trim())?;
        match headers.iter_mut().find(|(known, _)| known == key) {
            Some((_, held)) => *held = value,
            None => headers.push((key.to_owned(), value)),
        }
    }
    Some(headers)
}

/// `decodeURIComponent`, `None` where it throws.
fn decode_uri_component(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let digit = |byte: Option<u8>| (byte? as char).to_digit(16);
            let (high, low) = (digit(rest.next())?, digit(rest.next())?);
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

fn parse_protocol(text: &str) -> Option<Protocol> {
    match text {
        "http/json" => Some(Protocol::Json),
        "http/protobuf" => Some(Protocol::Protobuf),
        _ => None,
    }
}

/// A variable's value, or the warning a set but unreadable one gives.
#[derive(Clone)]
enum Setting<T> {
    Unset,
    Unreadable(String),
    Set(T),
}

impl<T: Clone> Setting<T> {
    fn read(env: &Env<'_>, name: &str, wants: &str, parse: impl Fn(&str) -> Option<T>) -> Self {
        match env.trimmed(name) {
            None => Self::Unset,
            Some(text) => parse(&text).map_or_else(
                || {
                    Self::Unreadable(format!(
                        "{name} is not {wants}, so the signals it configures are not exported"
                    ))
                },
                Self::Set,
            ),
        }
    }

    /// The signal's own variable claims the signal once set, valid or not.
    fn or(&self, generic: &Self) -> Self {
        match self {
            Self::Unset => generic.clone(),
            own => own.clone(),
        }
    }
}

struct Exporter {
    endpoint: Setting<url::Url>,
    protocol: Setting<Protocol>,
    headers: Setting<Vec<(String, String)>>,
}

impl Exporter {
    fn read(env: &Env<'_>, prefix: &str) -> Self {
        Self {
            endpoint: Setting::read(
                env,
                &format!("{prefix}ENDPOINT"),
                "an http or https URL",
                |text| {
                    url::Url::parse(text)
                        .ok()
                        .filter(|url| matches!(url.scheme(), "http" | "https"))
                },
            ),
            protocol: Setting::read(
                env,
                &format!("{prefix}PROTOCOL"),
                "http/protobuf or http/json",
                |text| parse_protocol(&text.to_lowercase()),
            ),
            headers: Setting::read(
                env,
                &format!("{prefix}HEADERS"),
                "a list of key=value pairs with percent-encoded values",
                parse_headers,
            ),
        }
    }
}

/// What the `OTEL_*` variables say of one signal.
enum Signal {
    Unset,
    Off,
    Export(Endpoint),
}

/// Adds a warning once, in the order the settings are used.
fn warn(warnings: &mut Vec<String>, warning: String) {
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

fn otel_signal(
    env: &Env<'_>,
    name: &str,
    generic: &Exporter,
    warnings: &mut Vec<String>,
) -> Signal {
    let upper = name.to_uppercase();
    let exporter = format!("OTEL_{upper}_EXPORTER");
    let mut ignored: Vec<String> = Vec::new();
    let (mut otlp, mut none) = (false, false);
    for entry in env.raw(&exporter).unwrap_or_default().split(',') {
        match entry.trim().to_lowercase().as_str() {
            "" => {}
            "otlp" => otlp = true,
            "none" => none = true,
            other => warn(&mut ignored, other.to_owned()),
        }
    }
    if !ignored.is_empty() {
        let were = if ignored.len() == 1 {
            "it was"
        } else {
            "they were"
        };
        let names = ignored.join(", ");
        warn(
            warnings,
            format!(
                "{exporter} names {names}, which T3 Code does not export to, so {were} ignored"
            ),
        );
    }
    if none && !otlp {
        return Signal::Off;
    }
    let own = Exporter::read(env, &format!("OTEL_EXPORTER_OTLP_{upper}_"));
    let is_own = !matches!(own.endpoint, Setting::Unset);
    let mut url = match own.endpoint.or(&generic.endpoint) {
        Setting::Unset => return Signal::Unset,
        Setting::Unreadable(warning) => {
            warn(warnings, warning);
            return Signal::Off;
        }
        Setting::Set(url) => url,
    };
    let mut off = false;
    let protocol = match own.protocol.or(&generic.protocol) {
        Setting::Unset => Protocol::Protobuf,
        Setting::Set(protocol) => protocol,
        Setting::Unreadable(warning) => {
            warn(warnings, warning);
            off = true;
            Protocol::Protobuf
        }
    };
    let headers = match own.headers.or(&generic.headers) {
        Setting::Unset => Vec::new(),
        Setting::Set(headers) => headers,
        Setting::Unreadable(warning) => {
            warn(warnings, warning);
            off = true;
            Vec::new()
        }
    };
    if off {
        return Signal::Off;
    }
    if !is_own {
        let slash = if url.path().ends_with('/') { "" } else { "/" };
        let path = format!("{}{slash}v1/{name}", url.path());
        url.set_path(&path);
    }
    Signal::Export(Endpoint {
        url: url.to_string(),
        source: "environment",
        variable: Some(if is_own {
            format!("OTEL_EXPORTER_OTLP_{upper}_ENDPOINT")
        } else {
            "OTEL_EXPORTER_OTLP_ENDPOINT".into()
        }),
        protocol,
        headers,
    })
}

/// A yes/no variable, or the text of one that is neither.
fn flag(env: &Env<'_>, name: &str, yes: &[&str], no: &[&str]) -> (Option<bool>, Option<String>) {
    let Some(value) = env.trimmed(name) else {
        return (None, None);
    };
    let lowered = value.to_lowercase();
    if yes.contains(&lowered.as_str()) {
        (Some(true), None)
    } else if no.contains(&lowered.as_str()) {
        (Some(false), None)
    } else {
        (None, Some(value))
    }
}

/// `T3CODE_OTEL_SDK_DISABLED` over `OTEL_SDK_DISABLED`, and which of them turned export off.
fn sdk_disabled(env: &Env<'_>, warnings: &mut Vec<String>) -> bool {
    let (t3, odd) = flag(env, "T3CODE_OTEL_SDK_DISABLED", &TRUE, &FALSE);
    if let Some(value) = odd {
        warnings.push(format!(
            "T3CODE_OTEL_SDK_DISABLED={value} is not a yes or a no and was ignored"
        ));
    }
    let (spec, odd) = flag(env, "OTEL_SDK_DISABLED", &["true"], &["false"]);
    if let Some(value) = odd {
        warnings.push(format!(
            "OTEL_SDK_DISABLED={value} was read as false; the OpenTelemetry specification recognizes only the string true, so use OTEL_SDK_DISABLED=true or T3CODE_OTEL_SDK_DISABLED to say it any other way"
        ));
    }
    t3.or(spec).unwrap_or(false)
}

/// The saved `observability` settings, which a server reads once, when it starts.
fn saved_urls(settings_path: &Path) -> Value {
    std::fs::read_to_string(settings_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map_or(Value::Null, |mut settings| settings["observability"].take())
}

/// The endpoints the desktop app hands over with its launch.
#[derive(Default)]
pub struct DesktopUrls {
    pub traces: Option<String>,
    pub metrics: Option<String>,
    pub logs: Option<String>,
}

impl DesktopUrls {
    fn get(&self, signal: &str) -> Option<&str> {
        match signal {
            "traces" => self.traces.as_deref(),
            "metrics" => self.metrics.as_deref(),
            _ => self.logs.as_deref(),
        }
    }
}

impl Observability {
    pub fn resolve(
        logs_dir: &Path,
        settings_path: &Path,
        desktop: DesktopUrls,
    ) -> Result<Self, ConfigError> {
        Self::from(
            &|name| std::env::var(name).ok(),
            logs_dir,
            &saved_urls(settings_path),
            &desktop,
        )
    }

    fn from(
        read: &dyn Fn(&str) -> Option<String>,
        logs_dir: &Path,
        saved: &Value,
        desktop: &DesktopUrls,
    ) -> Result<Self, ConfigError> {
        let env = Env(read);
        let bad = |name: &str, expected: &str| ConfigError::Variable {
            name: name.to_owned(),
            expected: format!("Expected {expected}"),
        };
        let info_or_above = match env.raw("T3CODE_TRACE_MIN_LEVEL").as_deref() {
            None | Some("Info" | "Warn" | "Error" | "Fatal" | "None") => true,
            Some("All" | "Trace" | "Debug") => false,
            Some(_) => {
                return Err(bad(
                    "T3CODE_TRACE_MIN_LEVEL",
                    r#""All" | "Fatal" | "Error" | "Warn" | "Info" | "Debug" | "Trace" | "None""#,
                ));
            }
        };
        let timing = env.boolean("T3CODE_TRACE_TIMING_ENABLED", true)?;
        let max_bytes = env.integer("T3CODE_TRACE_MAX_BYTES", 10 * 1024 * 1024)?;
        let max_files = env.integer("T3CODE_TRACE_MAX_FILES", 10)?;
        let window = env.integer("T3CODE_TRACE_BATCH_WINDOW_MS", 1_000)?;
        env.integer("T3CODE_OTLP_EXPORT_INTERVAL_MS", 10_000)?;
        let headers = match env.raw("T3CODE_OTLP_HEADERS") {
            None => Vec::new(),
            Some(text) => {
                parse_headers(&text).ok_or_else(|| bad("T3CODE_OTLP_HEADERS", "key=value pairs"))?
            }
        };
        let protocol = match env.raw("T3CODE_OTLP_PROTOCOL") {
            None => Protocol::Json,
            Some(text) => parse_protocol(&text)
                .ok_or_else(|| bad("T3CODE_OTLP_PROTOCOL", r#""http/json" | "http/protobuf""#))?,
        };

        let mut warnings = Vec::new();
        let disabled = sdk_disabled(&env, &mut warnings);
        let attributes = env.raw("OTEL_RESOURCE_ATTRIBUTES");
        if attributes.is_some_and(|text| {
            text.split(',').any(|pair| {
                pair.split_once('=').is_none_or(|(key, value)| {
                    decode_uri_component(key).is_none() || decode_uri_component(value).is_none()
                })
            })
        }) {
            // The value is left out because attributes can carry credentials.
            warnings.push("OTEL_RESOURCE_ATTRIBUTES is not a list of percent-encoded key=value pairs and was ignored".into());
        }
        let generic = Exporter::read(&env, "OTEL_EXPORTER_OTLP_");
        let mut endpoint = |name: &'static str| {
            if disabled {
                return None;
            }
            // Its warnings are given even when a T3CODE_* variable wins.
            let otel = otel_signal(&env, name, &generic, &mut warnings);
            let variable = format!("T3CODE_OTLP_{}_URL", name.to_uppercase());
            if let Some(url) = env.trimmed(&variable) {
                return Some(Endpoint {
                    url,
                    source: "environment",
                    variable: Some(variable),
                    protocol,
                    headers: headers.clone(),
                });
            }
            match otel {
                Signal::Export(endpoint) => Some(endpoint),
                Signal::Off => None,
                Signal::Unset => {
                    let key = format!("otlp{}{}Url", name[..1].to_uppercase(), &name[1..]);
                    let given = |url: Option<&str>| {
                        let url = url.map(str::trim).filter(|url| !url.is_empty())?;
                        Some(url.to_owned())
                    };
                    let saved = given(saved[&key].as_str());
                    // The desktop app passes the saved setting on, so only another one is its own.
                    let own = given(desktop.get(name)).filter(|url| Some(url) != saved.as_ref());
                    let (url, source, headers) = match own {
                        Some(url) => (url, "bootstrap", headers.clone()),
                        // A saved endpoint is not the operator's, so it does not get their headers.
                        None => (saved?, "settings", Vec::new()),
                    };
                    Some(Endpoint {
                        url,
                        source,
                        variable: None,
                        protocol,
                        headers,
                    })
                }
            }
        };
        let (traces, metrics, logs) = (endpoint("traces"), endpoint("metrics"), endpoint("logs"));
        if disabled {
            let t3 = flag(&env, "T3CODE_OTEL_SDK_DISABLED", &TRUE, &FALSE).0;
            warnings.push(if t3 == Some(true) {
                "T3CODE_OTEL_SDK_DISABLED is set, so no telemetry is exported, whatever configured it".into()
            } else {
                "OTEL_SDK_DISABLED is set, so no telemetry is exported, whatever configured it; set T3CODE_OTEL_SDK_DISABLED=false to export anyway".into()
            });
        }
        Ok(Self {
            traces,
            metrics,
            logs,
            trace_path: env
                .raw("T3CODE_TRACE_FILE")
                .map_or_else(|| logs_dir.join("server.trace.ndjson"), PathBuf::from),
            trace_max_bytes: u64::try_from(max_bytes).unwrap_or(0),
            trace_max_files: u32::try_from(max_files.max(1)).unwrap_or(u32::MAX),
            trace_batch_window: Duration::from_millis(u64::try_from(window).unwrap_or(0)),
            sample_routine_spans: timing && info_or_above,
            warnings,
        })
    }

    /// The config payload's `observability` entry (`loadServerConfig`).
    pub fn describe(&self, logs_dir: &Path) -> Value {
        let mut out = Map::new();
        out.insert(
            "logsDirectoryPath".into(),
            json!(logs_dir.display().to_string()),
        );
        out.insert("localTracingEnabled".into(), json!(true));
        for (name, endpoint) in [
            ("otlpTraces", &self.traces),
            ("otlpMetrics", &self.metrics),
            ("otlpLogs", &self.logs),
        ] {
            if let Some(endpoint) = endpoint {
                out.insert(format!("{name}Url"), json!(redact_url(&endpoint.url)));
                out.insert(format!("{name}Source"), json!(endpoint.source));
                out.insert(format!("{name}Variable"), json!(endpoint.variable));
            }
            out.insert(format!("{name}Enabled"), json!(endpoint.is_some()));
        }
        out.insert(
            "browserTraceUpload".into(),
            json!({
                "gzip": true,
                "sampleRoutineSpans": self.traces.is_none() && self.sample_routine_spans,
            }),
        );
        out.insert("relayTracingAllowed".into(), json!(relay_tracing_allowed()));
        Value::Object(out)
    }
}

/// `RelayTracing.allowedFor`: neither the environment nor a managed policy opted out.
fn relay_tracing_allowed() -> bool {
    !crate::host::managed_policy::telemetry_denied()
        && relay_tracing_enabled(&|name| std::env::var(name).ok())
}

fn relay_tracing_enabled(read: &dyn Fn(&str) -> Option<String>) -> bool {
    const CI: [&str; 13] = [
        "CI",
        "GITHUB_ACTIONS",
        "GITLAB_CI",
        "CIRCLECI",
        "TRAVIS",
        "BUILDKITE",
        "JENKINS_URL",
        "TEAMCITY_VERSION",
        "TF_BUILD",
        "BITBUCKET_BUILD_NUMBER",
        "CODEBUILD_BUILD_ID",
        "DRONE",
        "APPVEYOR",
    ];
    let env = Env(read);
    let is_ci = || {
        CI.iter().any(|name| {
            env.trimmed(name)
                .is_some_and(|value| !matches!(value.to_lowercase().as_str(), "false" | "0"))
        })
    };
    let telemetry = flag(&env, "T3CODE_TELEMETRY_ENABLED", &TRUE, &FALSE).0;
    env.raw("T3CODE_DESKTOP_SHELL_DISCOVERY_PENDING").as_deref() != Some("1")
        && telemetry.unwrap_or_else(|| !is_ci())
        && flag(&env, "DO_NOT_TRACK", &TRUE, &[]).0 != Some(true)
        && !sdk_disabled(&env, &mut Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(env: &[(&str, &str)], saved: Value) -> Observability {
        Observability::from(
            &|name| {
                env.iter()
                    .find(|(known, _)| *known == name)
                    .map(|(_, value)| (*value).to_owned())
            },
            Path::new("/logs"),
            &saved,
            &DesktopUrls::default(),
        )
        .unwrap()
    }

    /// The operator's collector headers must not go to an address a client saved.
    #[test]
    fn a_saved_endpoint_never_gets_the_operators_headers() {
        let saved = json!({"otlpTracesUrl": " http://s/v1/traces "});
        let headers = ("T3CODE_OTLP_HEADERS", "authorization=Bearer%20k");
        let traces = resolve(&[headers], saved.clone()).traces.unwrap();
        assert_eq!((traces.source, traces.headers), ("settings", vec![]));
        let traces = resolve(&[headers, ("T3CODE_OTLP_TRACES_URL", "http://t")], saved)
            .traces
            .unwrap();
        assert_eq!(
            traces.headers,
            [("authorization".into(), "Bearer k".into())]
        );
    }

    #[test]
    fn an_unreadable_otel_variable_turns_its_signal_off() {
        let base = ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c:4318/x?key=1");
        let config = resolve(
            &[base, ("OTEL_EXPORTER_OTLP_METRICS_HEADERS", "=v")],
            json!({"otlpMetricsUrl": "http://s"}),
        );
        assert_eq!(
            config.traces.unwrap().url,
            "http://c:4318/x/v1/traces?key=1"
        );
        assert_eq!(config.metrics, None);
        assert_eq!(config.warnings.len(), 1);
    }
}
