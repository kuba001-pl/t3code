//! Settings checks and lookups: `server.checkSecretSource` (`SecretCheck.ts` over
//! `SecretResolver.ts` and the 1Password driver), `server.checkOtlpEndpoint`
//! (`OtlpEndpointCheck.ts`), `server.getNpmRelease` (`cloud/npmRelease.ts`),
//! `server.listTextGeneratorModels` (`TextGenerators.ts`, `textGeneratorDrivers.ts`) and
//! `server.getProviderRuntimeModeLimits` (the Claude driver's `resolveClaudeModeAvailability`).

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::settings_redaction::{SECRET_REDACTED, is_secret_reference, redact_url};

// ---- secret providers ----

static ONE_PASSWORD_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    let name = r"[A-Za-z0-9._-](?:[A-Za-z0-9 ._-]*[A-Za-z0-9._-])?";
    Regex::new(&format!(
        r"^op://{name}(?:/{name}){{2,3}}(?:\?[a-z-]+=[A-Za-z0-9_-]+)?$"
    ))
    .expect("1Password reference pattern")
});
static ONE_PASSWORD_ACCOUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*$").expect("account pattern"));

/// `SecretResolver.label`: the configured provider's label, else its id.
pub fn secret_provider_label(settings: &Map<String, Value>, provider: &str) -> String {
    settings
        .get("secretProviders")
        .and_then(|p| p.get(provider))
        .and_then(|p| p.get("label"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or(provider)
        .to_owned()
}

/// The account a reference is read with: its provider is configured and this build can read it.
fn one_password_account<'a>(
    settings: &'a Map<String, Value>,
    reference: &Value,
) -> Option<&'a str> {
    let provider = reference.get("provider")?.as_str()?;
    let reference = reference.get("reference")?.as_str()?;
    let config = settings.get("secretProviders")?.get(provider)?;
    let account = config.get("config")?.get("account")?.as_str()?;
    (config.get("kind")?.as_str()? == "one_password"
        && reference.len() <= 1024
        && ONE_PASSWORD_REFERENCE.is_match(reference)
        && account.len() <= 253
        && ONE_PASSWORD_ACCOUNT.is_match(account))
    .then_some(account)
}

/// What `op` printed. `--cache=false` skips the `op daemon`, which hangs on prompts a background
/// server can't show.
async fn one_password(args: &[&str]) -> Option<String> {
    let output = tokio::process::Command::new("op")
        .arg("--cache=false")
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// One `op inject` costs one unlock for all of an account's references. A random separator behind
/// each keeps one secret from shifting the others.
async fn read_together(account: &str, references: &[&str]) -> Option<Vec<Option<String>>> {
    use std::io::Write;
    let separator = format!("__t3-secret-{}__", uuid::Uuid::new_v4());
    let mut template = tempfile::Builder::new()
        .prefix("t3code-op-inject-")
        .tempfile()
        .ok()?;
    for reference in references {
        write!(template, "{{{{ {reference} }}}}{separator}").ok()?;
    }
    let account = format!("--account={account}");
    let path = template.path().to_string_lossy().into_owned();
    let printed = one_password(&["inject", &account, "-i", &path]).await?;
    let mut values: Vec<&str> = printed.split(&separator).collect();
    let trailing = values.pop()?;
    (values.len() == references.len() && trailing.trim().is_empty())
        .then(|| values.into_iter().map(readable).collect())
}

/// A secret is passed on verbatim; surrounding whitespace can be part of it.
fn readable(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

/// `SecretResolver.read`, without its cache: only a configured provider this build can read
/// answers; an unreadable or blank secret is `None`.
pub async fn read_secret_references(
    settings: &Map<String, Value>,
    references: &[&Value],
) -> Vec<Option<String>> {
    let mut values = vec![None; references.len()];
    let mut accounts: Vec<(&str, Vec<usize>)> = Vec::new();
    for (index, reference) in references.iter().enumerate() {
        let Some(account) = one_password_account(settings, reference) else {
            continue;
        };
        match accounts.iter_mut().find(|(known, _)| *known == account) {
            Some((_, indexes)) => indexes.push(index),
            None => accounts.push((account, vec![index])),
        }
    }
    let text = |index: usize| references[index]["reference"].as_str().unwrap_or_default();
    for (account, indexes) in accounts {
        // One deadline covers the batch and the fallback.
        let _ = tokio::time::timeout(Duration::from_secs(45), async {
            if indexes.len() > 1 {
                let batch: Vec<&str> = indexes.iter().map(|index| text(*index)).collect();
                if let Some(read) = read_together(account, &batch).await {
                    for (index, value) in indexes.iter().zip(read) {
                        values[*index] = value;
                    }
                    return;
                }
            }
            let account = format!("--account={account}");
            for index in &indexes {
                let args = ["read", &account, "--no-newline", text(*index)];
                values[*index] = one_password(&args).await.as_deref().and_then(readable);
            }
        })
        .await;
    }
    values
}

pub async fn read_secret_reference(
    settings: &Map<String, Value>,
    reference: &Value,
) -> Option<String> {
    let read = read_secret_references(settings, &[reference]).await;
    read.into_iter().next().flatten()
}

/// `SecretCheck.check`'s answer for a source that was `read` or not.
pub fn secret_check(settings: &Map<String, Value>, source: &Value, read: bool) -> Value {
    if read {
        return json!({"_tag": "Resolved"});
    }
    let provider = source["provider"].as_str().unwrap_or_default();
    json!({
        "_tag": "Failed",
        "detail": format!(
            "Could not read this secret from \"{}\". Check the provider's settings and that its store is unlocked.",
            secret_provider_label(settings, provider)
        ),
    })
}

// ---- OTLP endpoint check ----

fn no_redirect_client(timeout: Duration) -> reqwest::Client {
    crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .expect("http client")
}

/// `OtlpEndpointCheck.check`. This server exports no telemetry of its own, so the only stored
/// endpoint is the saved one, checked without headers as at startup.
pub async fn check_otlp_endpoint(settings: &Map<String, Value>, payload: &Value) -> Value {
    let signal = payload
        .get("signal")
        .and_then(Value::as_str)
        .unwrap_or("traces");
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (key, body) = match signal {
        "metrics" => ("otlpMetricsUrl", r#"{"resourceMetrics":[]}"#),
        "logs" => ("otlpLogsUrl", r#"{"resourceLogs":[]}"#),
        _ => ("otlpTracesUrl", r#"{"resourceSpans":[]}"#),
    };
    let saved = settings
        .get("observability")
        .and_then(|o| o.get(key))
        .and_then(Value::as_str)
        .filter(|saved| !saved.is_empty());
    let target = match saved {
        Some(saved) if redact_url(saved) == url => saved.to_owned(),
        _ => url.to_owned(),
    };
    // `fetch` takes no address with credentials.
    let has_credentials = |url: url::Url| !url.username().is_empty() || url.password().is_some();
    if url::Url::parse(&target).is_ok_and(has_credentials) {
        return json!({"_tag": "Unreachable", "timedOut": false});
    }
    let started = Instant::now();
    let response = no_redirect_client(Duration::from_secs(5))
        .post(&target)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await;
    match response {
        Err(error) if error.is_timeout() => json!({"_tag": "Unreachable", "timedOut": true}),
        Err(_) => json!({"_tag": "Unreachable", "timedOut": false}),
        Ok(response) => {
            let status = response.status().as_u16();
            if !(200..300).contains(&status) {
                return json!({"_tag": "Rejected", "status": status});
            }
            json!({"_tag": "Accepted", "latencyMs": started.elapsed().as_millis() as u64})
        }
    }
}

// ---- npm release ----

static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$").expect("version pattern"));
static SPEC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:latest|nightly|\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)$").expect("spec pattern")
});

type ReleaseResult = Result<Value, String>;
static NPM_CACHE: LazyLock<Mutex<Vec<(String, Instant, ReleaseResult)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

fn npm_error(reason: &str) -> Value {
    json!({"_tag": "ServerNpmReleaseError", "reason": reason})
}

/// `toRelease`: npm prints a bare version string when the release has no `t3code` field.
fn to_release(spec: &str, text: &str) -> ReleaseResult {
    let invalid = || "npm returned invalid release metadata.".to_owned();
    let parsed: Value = serde_json::from_str(text).map_err(|_| invalid())?;
    let manifest = match &parsed {
        Value::String(version) => json!({"version": version}),
        Value::Array(items) if items.len() == 1 => items[0].clone(),
        Value::Object(_) => parsed.clone(),
        _ => return Err(invalid()),
    };
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| VERSION.is_match(v))
        .ok_or_else(invalid)?;
    if spec != "latest" && spec != "nightly" && version != spec {
        return Err(invalid());
    }
    let mut release = json!({"version": version});
    if let Some(migration) = manifest
        .get("t3code")
        .and_then(|t| t.get("databaseMigration"))
        .and_then(Value::as_i64)
    {
        release["databaseMigration"] = json!(migration);
    }
    Ok(release)
}

async fn lookup_release(spec: &str) -> ReleaseResult {
    let Some(npm) = crate::workspace::editor::which("npm") else {
        let unreachable =
            || "npm is not installed and the public npm registry could not be reached.".to_owned();
        let response = crate::http_client::builder()
            .build()
            .map_err(|_| unreachable())?
            .get(format!("https://registry.npmjs.org/t3/{spec}"))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| unreachable())?;
        if response.status().as_u16() == 404 {
            return Ok(Value::Null);
        }
        if !response.status().is_success() {
            return Err(unreachable());
        }
        let text = response.text().await.map_err(|_| unreachable())?;
        return to_release(spec, &text);
    };
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(npm)
            .args([
                "view",
                "--global",
                "--json",
                &format!("t3@{spec}"),
                "version",
                "t3code",
            ])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let output = match output {
        Err(_) => return Err("npm returned an incomplete response.".to_owned()),
        Ok(Err(_)) => return Err("npm could not complete the lookup.".to_owned()),
        Ok(Ok(output)) => output,
    };
    let Ok(stdout) = String::from_utf8(output.stdout) else {
        return Err("npm returned an incomplete response.".to_owned());
    };
    if stdout.len() > 256 * 1024 {
        return Err("npm returned an incomplete response.".to_owned());
    }
    if !output.status.success() {
        let code = serde_json::from_str::<Value>(&stdout)
            .ok()
            .and_then(|v| v.pointer("/error/code").cloned());
        if code == Some(json!("E404")) {
            return Ok(Value::Null);
        }
        return Err("npm could not read release metadata.".to_owned());
    }
    to_release(spec, &stdout)
}

/// `NpmRelease.get`, cached for a minute per spec.
pub async fn npm_release(payload: &Value) -> Result<Value, Value> {
    let spec = payload
        .get("spec")
        .and_then(Value::as_str)
        .filter(|spec| spec.len() <= 64 && SPEC.is_match(spec))
        .ok_or_else(|| npm_error("Invalid release version or track."))?
        .to_owned();
    {
        let cache = NPM_CACHE.lock().expect("npm cache");
        if let Some((_, _, result)) = cache
            .iter()
            .find(|(key, at, _)| *key == spec && at.elapsed() < Duration::from_secs(60))
        {
            return result.clone().map_err(|reason| npm_error(&reason));
        }
    }
    let result = lookup_release(&spec).await;
    let mut cache = NPM_CACHE.lock().expect("npm cache");
    cache.retain(|(key, at, _)| *key != spec && at.elapsed() < Duration::from_secs(60));
    if cache.len() >= 32 {
        let _ = cache.remove(0);
    }
    cache.push((spec, Instant::now(), result.clone()));
    result.map_err(|reason| npm_error(&reason))
}

// ---- text generators ----

type ModelCache = Vec<(String, Value, Vec<Value>)>;
static MODEL_CACHE: LazyLock<Mutex<ModelCache>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn generator_label(config: &Value) -> String {
    if let Some(label) = config
        .get("label")
        .and_then(Value::as_str)
        .filter(|l| !l.is_empty())
    {
        return label.to_owned();
    }
    config
        .get("baseUrl")
        .and_then(Value::as_str)
        .and_then(|base| url::Url::parse(base).ok())
        .and_then(|url| {
            let host = url.host_str()?.to_owned();
            Some(match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host,
            })
        })
        .unwrap_or_else(|| "The model API".to_owned())
}

fn endpoint(base: &str, path: &str) -> Option<String> {
    let mut url = url::Url::parse(base).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    let pathname = format!("{}{path}", url.path().trim_end_matches('/'));
    url.set_path(&pathname);
    Some(url.to_string())
}

fn describe_status(label: &str, status: u16, message: Option<&str>) -> String {
    let reason = match status {
        401 | 403 => "rejected the API key".to_owned(),
        404 => "couldn't find that model or endpoint".to_owned(),
        429 => "is rate-limiting requests".to_owned(),
        _ => format!("returned HTTP {status}"),
    };
    let detail: Option<String> = message
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| m.encode_utf16().take(300).collect::<Vec<_>>())
        .map(|units| {
            String::from_utf16_lossy(&units)
                .trim_end_matches('\u{fffd}')
                .to_owned()
        });
    match detail {
        Some(detail) => format!("{label} {reason}: {detail}"),
        None => format!("{label} {reason}."),
    }
}

/// `sendJson`: a 2xx JSON body, or a readable error.
async fn send_json(label: &str, request: reqwest::RequestBuilder) -> Result<Value, String> {
    let response = request
        .send()
        .await
        .map_err(|_| format!("Couldn't reach {label}. Check the base URL and your connection."))?;
    let status = response.status().as_u16();
    let body: Option<Value> = response.json().await.ok();
    if !(200..300).contains(&status) {
        let message = body
            .as_ref()
            .and_then(|b| b.pointer("/error/message"))
            .and_then(Value::as_str);
        return Err(describe_status(label, status, message));
    }
    body.ok_or_else(|| format!("{label} returned a reply T3 Code couldn't read."))
}

fn read_model(id: &str, name: Option<&str>) -> Option<Value> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let name = name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(id);
    Some(json!({"id": id, "name": name}))
}

fn sort_models(models: &mut [Value]) {
    models.sort_by(|a, b| {
        crate::workspace::entries::locale_compare(
            a["id"].as_str().unwrap_or_default(),
            b["id"].as_str().unwrap_or_default(),
        )
    });
}

fn http_client() -> reqwest::Client {
    // A redirect could carry the key to another origin.
    crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("http client")
}

async fn list_models_from(
    kind: &str,
    base: &str,
    api_key: &str,
    label: &str,
) -> Result<Vec<Value>, String> {
    let client = http_client();
    let unreadable = || format!("{label} returned a reply T3 Code couldn't read.");
    let models_url = endpoint(base, "/models").ok_or_else(|| {
        format!("Couldn't reach {label}. Check the base URL and your connection.")
    })?;
    let work = async {
        if kind == "anthropic" {
            let mut models: Vec<Value> = Vec::new();
            let mut after: Option<String> = None;
            for _ in 0..10 {
                let mut page_url = url::Url::parse(&models_url).map_err(|_| unreadable())?;
                page_url.query_pairs_mut().append_pair("limit", "1000");
                if let Some(after) = &after {
                    page_url.query_pairs_mut().append_pair("after_id", after);
                }
                let page = send_json(
                    label,
                    client
                        .get(page_url.as_str())
                        .header("x-api-key", api_key)
                        .header("anthropic-version", "2023-06-01"),
                )
                .await?;
                let data = page["data"].as_array().ok_or_else(unreadable)?;
                for entry in data {
                    let id = entry["id"].as_str().ok_or_else(unreadable)?;
                    if let Some(model) = read_model(id, entry["display_name"].as_str()) {
                        models.retain(|m| m["id"] != model["id"]);
                        models.push(model);
                    }
                }
                let last = page["last_id"].as_str().map(str::to_owned);
                if page["has_more"] != json!(true) || last.is_none() || last == after {
                    break;
                }
                after = last;
            }
            sort_models(&mut models);
            Ok(models)
        } else {
            let mut request = client.get(&models_url);
            if !api_key.is_empty() {
                request = request.bearer_auth(api_key);
            }
            let list = send_json(label, request).await?;
            let data = list["data"].as_array().ok_or_else(unreadable)?;
            let mut models = Vec::new();
            for entry in data {
                let id = entry["id"].as_str().ok_or_else(unreadable)?;
                models.extend(read_model(id, entry["name"].as_str()));
            }
            sort_models(&mut models);
            Ok(models)
        }
    };
    tokio::time::timeout(Duration::from_secs(25), work)
        .await
        .unwrap_or_else(|_| Err(format!("{label} took too long to respond.")))
}

async fn generate(
    kind: &str,
    base: &str,
    api_key: &str,
    label: &str,
    model: &str,
) -> Result<(), String> {
    let client = http_client();
    let unreachable = || format!("Couldn't reach {label}. Check the base URL and your connection.");
    let work = async {
        if kind == "anthropic" {
            let url = endpoint(base, "/messages").ok_or_else(unreachable)?;
            let message = send_json(
                label,
                client
                    .post(url)
                    .header("x-api-key", api_key)
                    .header("anthropic-version", "2023-06-01")
                    .json(&json!({"model": model, "max_tokens": 8192,
                        "messages": [{"role": "user", "content": "Reply with OK."}]})),
            )
            .await?;
            if message["stop_reason"] == "max_tokens" {
                return Err(format!("{label} reached its output limit."));
            }
            let text: String = message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|block| block["type"] == "text")
                .filter_map(|block| block["text"].as_str())
                .collect();
            if text.trim().is_empty() {
                return Err(format!("{label} returned no text."));
            }
            Ok(())
        } else {
            let url = endpoint(base, "/chat/completions").ok_or_else(unreachable)?;
            let mut request = client.post(url).json(&json!({"model": model,
                "messages": [{"role": "user", "content": "Reply with OK."}]}));
            if !api_key.is_empty() {
                request = request.bearer_auth(api_key);
            }
            let completion = send_json(label, request).await?;
            let choice = &completion["choices"][0];
            if choice["finish_reason"] == "length" {
                return Err(format!("{label} reached its output limit."));
            }
            if choice["message"]["content"]
                .as_str()
                .is_none_or(|t| t.trim().is_empty())
            {
                return Err(format!("{label} returned no text."));
            }
            Ok(())
        }
    };
    tokio::time::timeout(Duration::from_secs(120), work)
        .await
        .unwrap_or_else(|_| Err(format!("{label} took too long to respond.")))
}

/// `TextGenerators.listModels`. `settings` carries hydrated credentials.
pub async fn list_text_generator_models(
    settings: &Map<String, Value>,
    payload: &Value,
) -> Result<Value, Value> {
    let fail = |detail: String| json!({"_tag": "TextGeneratorError", "detail": detail});
    if super::managed_policy::has_driver_allow_list() {
        return Err(fail(
            "Your organization's provider policy turns off text generators.".into(),
        ));
    }
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let saved = settings
        .get("textGenerators")
        .and_then(|g| g.get(id))
        .cloned();
    let config = match payload.get("config") {
        None => saved.clone(),
        Some(input) if input.get("apiKey") == Some(&json!(SECRET_REDACTED)) => {
            // The saved key goes only to the endpoint it was saved for.
            let mut config = input.clone();
            let same_endpoint =
                saved.as_ref().and_then(|s| s.get("baseUrl")) == input.get("baseUrl");
            config["apiKey"] = match (&saved, same_endpoint) {
                (Some(saved), true) => saved.get("apiKey").cloned().unwrap_or(json!("")),
                _ => json!(""),
            };
            Some(config)
        }
        Some(input) => Some(input.clone()),
    };
    let Some(mut config) = config else {
        return Err(fail("That text generator no longer exists.".to_owned()));
    };
    for (key, default) in [("apiKey", json!("")), ("enabled", json!(true))] {
        if config.get(key).is_none() {
            config[key] = default;
        }
    }
    let test = payload.get("test") == Some(&json!(true));
    let fresh = payload.get("config").is_some() || test;
    if !fresh && payload.get("refresh") != Some(&json!(true)) {
        let cache = MODEL_CACHE.lock().expect("model cache");
        if let Some((_, _, models)) = cache
            .iter()
            .find(|(key, cached, _)| key == id && *cached == config)
        {
            return Ok(json!({"models": models}));
        }
    }
    let label = generator_label(&config);
    let api_key = if is_secret_reference(&config["apiKey"]) {
        match read_secret_reference(settings, &config["apiKey"]).await {
            Some(secret) => secret,
            None => {
                let provider = config["apiKey"]["provider"].as_str().unwrap_or_default();
                return Err(fail(format!(
                    "Could not read the credential from the secret provider \"{}\". Unlock or fix it in Settings, then try again.",
                    secret_provider_label(settings, provider)
                )));
            }
        }
    } else {
        config["apiKey"].as_str().unwrap_or_default().to_owned()
    };
    let kind = config["kind"]
        .as_str()
        .unwrap_or("openaiCompatible")
        .to_owned();
    let base = config["baseUrl"].as_str().unwrap_or_default().to_owned();
    let models = list_models_from(&kind, &base, &api_key, &label)
        .await
        .map_err(fail)?;
    if test {
        static CHEAP: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)haiku|mini|flash|nano").expect("cheap pattern"));
        let model = payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                models
                    .iter()
                    .find(|m| CHEAP.is_match(m["id"].as_str().unwrap_or_default()))
                    .or(models.first())
                    .and_then(|m| m["id"].as_str().map(str::to_owned))
            });
        let Some(model) = model else {
            return Err(fail(format!("{label} lists no models to test with.")));
        };
        generate(&kind, &base, &api_key, &label, &model)
            .await
            .map_err(fail)?;
        return Ok(json!({"models": models, "testedModel": model}));
    }
    let mut cache = MODEL_CACHE.lock().expect("model cache");
    cache.retain(|(key, _, _)| key != id);
    cache.push((id.to_owned(), config, models.clone()));
    Ok(json!({"models": models}))
}

// ---- runtime mode limits ----

fn claude_auto_disabled(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(settings) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    settings.get("disableAutoMode") == Some(&json!("disable"))
        || settings.pointer("/permissions/disableAutoMode") == Some(&json!("disable"))
}

fn claude_managed_settings_path() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.json")
    } else {
        PathBuf::from("/etc/claude-code/managed-settings.json")
    }
}

/// `ProviderRegistry.runtimeModeLimits`: only Claude reports limits, read from its settings files
/// (managed, then user, then the project's) without starting Claude.
pub fn runtime_mode_limits(settings: &Map<String, Value>, instance_id: &str, cwd: &Path) -> Value {
    let driver = settings
        .get("providerInstances")
        .and_then(|p| p.get(instance_id))
        .and_then(|i| i.get("driver"))
        .and_then(Value::as_str)
        .unwrap_or(instance_id);
    if driver != "claudeAgent" {
        return json!([]);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    let reason = if claude_auto_disabled(&claude_managed_settings_path())
        || claude_auto_disabled(&config_dir.join("remote-settings.json"))
    {
        Some("managed-settings")
    } else if claude_auto_disabled(&config_dir.join("settings.json")) {
        Some("user-settings")
    } else if claude_auto_disabled(&cwd.join(".claude/settings.json"))
        || claude_auto_disabled(&cwd.join(".claude/settings.local.json"))
    {
        Some("project-settings")
    } else {
        None
    };
    match reason {
        Some(reason) => json!([{"mode": "auto", "reason": reason}]),
        None => json!([]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_manifests_decode_like_node() {
        assert_eq!(
            to_release("latest", "\"0.1.16\""),
            Ok(json!({"version": "0.1.16"}))
        );
        assert_eq!(
            to_release(
                "latest",
                r#"{"version":"0.1.16","t3code":{"databaseMigration":135}}"#
            ),
            Ok(json!({"version": "0.1.16", "databaseMigration": 135}))
        );
        assert!(to_release("0.1.15", "\"0.1.16\"").is_err());
    }

    #[test]
    fn endpoints_drop_query_and_trailing_slashes() {
        assert_eq!(
            endpoint("https://api.example.com/v1/?", "/models").as_deref(),
            Some("https://api.example.com/v1/models")
        );
    }

    #[test]
    fn status_details_match_the_driver() {
        assert_eq!(describe_status("X", 401, None), "X rejected the API key.");
        assert_eq!(
            describe_status("X", 500, Some(" boom ")),
            "X returned HTTP 500: boom"
        );
    }
}
