//! `makeCliproxyApi`: the management API of a CLIProxyAPI hub. The hub lists its accounts and
//! sends one upstream request at a time with an account's own token, which never reaches T3 Code.

use std::error::Error;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Semaphore;
use url::Url;

use super::decode::{self, Decoded};
use super::readings;

const CODEX_BASE: &str = "https://chatgpt.com/backend-api/wham";
const CREDITS_PATH: &str = "rate-limit-reset-credits";
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const GROK_USAGE_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const GROK_CLI_VERSION: &str = "1.0.77";
const MANAGEMENT_TIMEOUT: Duration = Duration::from_secs(15);
const OPTIONAL_CALL_TIMEOUT: Duration = Duration::from_secs(2);
const READ_CONCURRENCY: usize = 16;
const CREDIT_REDEEM_NAMESPACE: [u8; 16] = [
    0x6f, 0x1c, 0x2a, 0x9e, 0x2d, 0x4b, 0x4c, 0x1e, 0x9a, 0x7f, 0x3b, 0x8d, 0x5e, 0x0c, 0x1a, 0x42,
];

pub struct Hub<'a> {
    pub url: &'a str,
    pub management_key: &'a str,
}

/// Why a hub call failed: words that hold no credential, or an answer nobody could read.
enum Failure {
    Said(String),
    Unreadable,
}

impl From<()> for Failure {
    fn from((): ()) -> Self {
        Self::Unreadable
    }
}

impl Failure {
    fn or(self, fallback: &str) -> String {
        match self {
            Self::Said(detail) => detail,
            Self::Unreadable => fallback.to_owned(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Codex,
    Claude,
    Grok,
}

impl Provider {
    fn of(name: &str) -> Option<Self> {
        match name {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            "xai" => Some(Self::Grok),
            _ => None,
        }
    }

    fn driver(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claudeAgent",
            Self::Grok => "grok",
        }
    }

    /// The hub puts the account's token where `$TOKEN$` stands.
    fn header(self, account: &Account) -> Value {
        let mut header = json!({"Authorization": "Bearer $TOKEN$"});
        match self {
            Self::Codex => {
                header["Content-Type"] = json!("application/json");
                header["OpenAI-Beta"] = json!("codex-1");
                header["Originator"] = json!("Codex Desktop");
                if let Some(id) = account.chatgpt_id.as_deref().filter(|id| !id.is_empty()) {
                    header["Chatgpt-Account-Id"] = json!(id);
                }
            }
            Self::Claude => {
                header["anthropic-beta"] = json!("oauth-2025-04-20");
                // The usage endpoint can answer 429 without a Claude Code user agent.
                header["User-Agent"] = json!("claude-code/2.1.273");
            }
            Self::Grok => {
                header["x-xai-token-auth"] = json!("xai-grok-cli");
                header["x-grok-client-version"] = json!(GROK_CLI_VERSION);
                header["User-Agent"] = json!(format!("grok-cli/{GROK_CLI_VERSION}"));
            }
        }
        header
    }
}

struct Account {
    id: String,
    auth_index: String,
    provider: String,
    email: Option<String>,
    disabled: bool,
    chatgpt_id: Option<String>,
    plan: Option<String>,
}

impl Account {
    fn decode(file: &Value) -> Decoded<Self> {
        decode::object(file)?;
        let text = |key: &str| -> Decoded<String> {
            Ok(decode::string(decode::required(file, key)?)?.to_owned())
        };
        let disabled = match file.get("disabled") {
            None => false,
            Some(disabled) => disabled.as_bool().ok_or(())?,
        };
        let (mut chatgpt_id, mut plan) = (None, None);
        if let Some(token) = file.get("id_token") {
            decode::object(token)?;
            let field = |key: &str| -> Decoded<Option<String>> {
                Ok(decode::optional_str(token, key)?.map(str::to_owned))
            };
            chatgpt_id = field("chatgpt_account_id")?;
            let listed = field("chatgpt_plan_type")?;
            plan = field("plan_type")?.or(listed);
        }
        Ok(Self {
            id: text("id")?,
            auth_index: text("auth_index")?,
            provider: text("provider")?,
            email: decode::optional_str(file, "email")?.map(str::to_owned),
            disabled,
            chatgpt_id,
            plan,
        })
    }
}

pub(super) fn http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::http_client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client")
    })
}

/// The code Node's `fetch` would have failed with (`nodeErrorCode`).
pub(crate) fn node_error_code(error: &reqwest::Error) -> Option<&'static str> {
    let mut source: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(at) = source {
        if let Some(io) = at.downcast_ref::<std::io::Error>() {
            let network = match io.kind() {
                std::io::ErrorKind::ConnectionRefused => Some("ECONNREFUSED"),
                std::io::ErrorKind::ConnectionReset => Some("ECONNRESET"),
                std::io::ErrorKind::HostUnreachable => Some("EHOSTUNREACH"),
                std::io::ErrorKind::NetworkUnreachable => Some("ENETUNREACH"),
                std::io::ErrorKind::TimedOut => Some("ETIMEDOUT"),
                _ => None,
            };
            if let Some(code) = network.or_else(|| crate::workspace::wire::errno_code(io)) {
                return Some(code);
            }
        }
        let text = at.to_string();
        for (said, code) in [
            ("UnknownIssuer", "UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
            ("CaUsedAsEndEntity", "DEPTH_ZERO_SELF_SIGNED_CERT"),
            ("NotValidForName", "ERR_TLS_CERT_ALTNAME_INVALID"),
            (
                "certificate not valid for name",
                "ERR_TLS_CERT_ALTNAME_INVALID",
            ),
            ("InvalidContentType", "ERR_SSL_WRONG_VERSION_NUMBER"),
            ("Expired", "CERT_HAS_EXPIRED"),
            ("certificate expired", "CERT_HAS_EXPIRED"),
            ("Temporary failure in name resolution", "EAI_AGAIN"),
            ("failed to lookup address", "ENOTFOUND"),
            (
                "connection closed before message completed",
                "UND_ERR_SOCKET",
            ),
        ] {
            if text.contains(said) {
                return Some(code);
            }
        }
        source = at.source();
    }
    None
}

const UNTRUSTED: [&str; 2] = [
    "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
    "DEPTH_ZERO_SELF_SIGNED_CERT",
];

fn describe(error: &reqwest::Error) -> String {
    match node_error_code(error) {
        Some(code) if UNTRUSTED.contains(&code) => format!(
            "The hub's TLS certificate is not trusted ({code}). If it comes from a private CA, add that CA to NODE_EXTRA_CA_CERTS."
        ),
        Some(code) => format!("The hub request failed ({code})."),
        None => "The hub management request failed.".to_owned(),
    }
}

/// The base path of the hub at `path`: people often paste its web panel, `management.html`.
pub fn base_path(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    let panel = "/management.html";
    match path.len().checked_sub(panel.len()) {
        Some(at) if path.is_char_boundary(at) && path[at..].eq_ignore_ascii_case(panel) => {
            &path[..at]
        }
        _ => path,
    }
}

impl Hub<'_> {
    async fn management(&self, path: &str, body: Option<Value>) -> Result<Value, Failure> {
        let invalid = || Failure::Said("The hub URL is not valid.".to_owned());
        let mut base = Url::parse(self.url).map_err(|_| invalid())?;
        // `fetch` refuses a URL with a login in it.
        if !base.username().is_empty() || base.password().is_some() {
            return Err(Failure::Said(
                "The hub management request failed.".to_owned(),
            ));
        }
        // Unlike `base_path`, this drops one trailing slash and no more.
        let path_of = base.path().strip_suffix('/').unwrap_or(base.path());
        let folder = match base_path(path_of) {
            panel if panel.len() + "/management.html".len() == path_of.len() => panel,
            _ => path_of,
        };
        let folder = format!("{folder}/");
        base.set_path(&folder);
        let url = base
            .join(&format!("v0/management/{path}"))
            .map_err(|_| invalid())?;
        let client = http_client();
        let request = match body {
            None => client.get(url),
            Some(body) => client.post(url).json(&body),
        }
        .header("authorization", format!("Bearer {}", self.management_key));
        let failed = || Failure::Said("The hub management request failed.".to_owned());
        let read = async {
            let response = request
                .send()
                .await
                .map_err(|error| Failure::Said(describe(&error)))?;
            let status = response.status();
            // `redirect: "error"`.
            if status.is_redirection() && response.headers().contains_key("location") {
                return Err(failed());
            }
            if !status.is_success() {
                return Err(Failure::Said(format!(
                    "The hub answered with HTTP {}.",
                    status.as_u16()
                )));
            }
            let text = response.text().await.map_err(|_| failed())?;
            // An empty answer reads as null, like Effect's `response.json`.
            if text.is_empty() {
                return Ok(Value::Null);
            }
            serde_json::from_str(&text).map_err(|_| failed())
        };
        tokio::time::timeout(MANAGEMENT_TIMEOUT, read)
            .await
            .unwrap_or_else(|_| {
                Err(Failure::Said(
                    "The hub did not answer within 15 seconds.".to_owned(),
                ))
            })
    }

    async fn accounts(&self) -> Result<Vec<Account>, Failure> {
        let answer = self.management("auth-files", None).await?;
        let files = decode::required(decode::object(&answer)?, "files")?
            .as_array()
            .ok_or(())?;
        Ok(files
            .iter()
            .map(Account::decode)
            .collect::<Decoded<Vec<_>>>()?)
    }

    /// The models the hub routes to an account; `None` from a hub too old to say.
    async fn routed_models(&self, account: &Account) -> Option<Vec<String>> {
        let name = crate::forge::remote::encode_uri_component(&account.id);
        let read = async {
            let path = format!("auth-files/models?name={name}");
            let answer = self.management(&path, None).await?;
            let models = decode::required(decode::object(&answer)?, "models")?
                .as_array()
                .ok_or(())?;
            let mut out = Vec::new();
            for model in models {
                let id = decode::string(decode::required(decode::object(model)?, "id")?)?.trim();
                if !id.is_empty() {
                    out.push(id.to_owned());
                }
            }
            Ok::<_, Failure>(out)
        };
        tokio::time::timeout(OPTIONAL_CALL_TIMEOUT, read)
            .await
            .ok()?
            .ok()
    }

    /// One upstream request with the account's token: a GET, or a JSON POST of `data`.
    async fn call(
        &self,
        account: &Account,
        provider: Provider,
        url: &str,
        data: Option<&Value>,
    ) -> Result<String, Failure> {
        let mut request = json!({
            "auth_index": account.auth_index,
            "method": if data.is_some() { "POST" } else { "GET" },
            "url": url,
            "header": provider.header(account),
        });
        if let Some(data) = data {
            request["data"] = json!(data.to_string());
        }
        let answer = self.management("api-call", Some(request)).await?;
        decode::object(&answer)?;
        let status = decode::number(decode::required(&answer, "status_code")?)?;
        let body = decode::string(decode::required(&answer, "body")?)?;
        if !(200.0..300.0).contains(&status) {
            return Err(Failure::Said(format!(
                "The provider refused the hub request (HTTP {}).",
                readings::js_number(status)
            )));
        }
        Ok(body.to_owned())
    }

    /// The plan and limits of one account.
    async fn read_usage(
        &self,
        account: &Account,
        provider: Provider,
        checked_at: &str,
    ) -> Result<(Option<String>, Value), Failure> {
        match provider {
            Provider::Codex => {
                let usage_url = format!("{CODEX_BASE}/usage");
                let credits_url = format!("{CODEX_BASE}/{CREDITS_PATH}");
                let credits = async {
                    let read = self.call(account, provider, &credits_url, None);
                    let body = tokio::time::timeout(OPTIONAL_CALL_TIMEOUT, read)
                        .await
                        .ok()?
                        .ok()?;
                    readings::credits(&body, crate::time::now_ms()).ok()
                };
                let usage = async {
                    let body = self.call(account, provider, &usage_url, None).await?;
                    Ok::<_, Failure>(readings::codex(&body, account.plan.as_deref(), checked_at)?)
                };
                // A failed usage read does not wait for the credits.
                tokio::pin!(credits, usage);
                let mut listed = None;
                let ((plan, mut limits), credits) = loop {
                    tokio::select! {
                        read = &mut usage => {
                            let read = read?;
                            let credits = match listed {
                                Some(credits) => credits,
                                None => credits.await,
                            };
                            break (read, credits);
                        }
                        credits = &mut credits, if listed.is_none() => listed = Some(credits),
                    }
                };
                if let Some(credits) = credits {
                    limits["resetCredits"] = readings::reset_credits(&credits);
                }
                Ok((plan_label(plan.as_deref()).map(str::to_owned), limits))
            }
            Provider::Claude => {
                let body = self.call(account, provider, CLAUDE_USAGE_URL, None).await?;
                let limits = readings::claude(&body, checked_at)?;
                Ok((Some("Claude Subscription".to_owned()), limits))
            }
            Provider::Grok => {
                let body = self.call(account, provider, GROK_USAGE_URL, None).await?;
                Ok((None, readings::grok(&body, checked_at)?))
            }
        }
    }

    async fn read_account(&self, account: &Account, provider: Provider) -> Value {
        let checked_at = crate::time::now_iso();
        let mut out = json!({"id": account.id, "driver": provider.driver()});
        if let Some(email) = account.email.as_deref().filter(|email| !email.is_empty()) {
            out["email"] = json!(email);
        }
        if let Some(id) = account
            .chatgpt_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            out["workspaceId"] = json!(id);
        }
        match self.read_usage(account, provider, &checked_at).await {
            Ok((plan, limits)) => {
                // A Codex plan without a name is sent as null.
                if plan.is_some() || provider == Provider::Codex {
                    out["plan"] = json!(plan);
                }
                out["usageLimits"] = limits;
            }
            Err(failure) => {
                let message = failure.or("The hub could not read this account's usage.");
                out["usageLimits"] = readings::unreadable(&checked_at, &message);
            }
        }
        out
    }

    /// `readAccounts`: every enabled account T3 Code can read, and the names of the providers of
    /// those it cannot.
    pub async fn read_accounts(&self) -> Result<(Vec<Value>, Vec<String>), String> {
        let accounts = self
            .accounts()
            .await
            .map_err(|failure| failure.or("The hub could not list accounts."))?;
        let readable: Vec<(&Account, Provider)> = accounts
            .iter()
            .filter(|account| !account.disabled)
            .filter_map(|account| Some((account, Provider::of(&account.provider)?)))
            .collect();
        let mut unread: Vec<String> = accounts
            .iter()
            .filter(|account| !account.disabled && Provider::of(&account.provider).is_none())
            .map(|account| account.provider.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect();
        unread.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        unread.dedup();
        let permits = Semaphore::new(READ_CONCURRENCY);
        // Model lists are optional: they run apart from the quota reads, under one short deadline.
        let (readings, models) = tokio::join!(
            futures_util::future::join_all(readable.iter().map(async |(account, provider)| {
                let _permit = permits.acquire().await;
                self.read_account(account, *provider).await
            })),
            futures_util::future::join_all(
                readable
                    .iter()
                    .map(|(account, _)| self.routed_models(account))
            ),
        );
        let listed = readings
            .into_iter()
            .zip(models)
            .map(|(mut reading, models)| {
                if let Some(models) = models {
                    reading["models"] = json!(models);
                }
                reading
            })
            .collect();
        Ok((listed, unread))
    }

    /// `consume`: redeems a banked Codex reset, then clears the hub's own cooldown.
    pub async fn consume(&self, account_id: &str, credit_id: &str) -> Result<Value, String> {
        self.redeem(account_id, credit_id)
            .await
            .map_err(|failure| failure.or("The hub returned an unexpected reset-credit response."))
    }

    async fn redeem(&self, account_id: &str, credit_id: &str) -> Result<Value, Failure> {
        let accounts = self.accounts().await?;
        let Some(account) = accounts
            .iter()
            .find(|account| account.id == account_id)
            .filter(|account| !account.disabled && account.provider == "codex")
        else {
            return Err(Failure::Said(
                "The Codex hub account is missing or disabled.".to_owned(),
            ));
        };
        let owner = account.chatgpt_id.as_deref().unwrap_or(&account.id);
        let data = json!({
            "redeem_request_id": redeem_request_id(owner, credit_id),
            "credit_id": credit_id,
        });
        let url = format!("{CODEX_BASE}/{CREDITS_PATH}/consume");
        let body = self
            .call(account, Provider::Codex, &url, Some(&data))
            .await?;
        let answer = decode::parse(&body)?;
        let outcome = match answer["code"].as_str() {
            Some("reset") => "reset",
            Some("nothing_to_reset") => "nothingToReset",
            Some("no_credit") => "noCredit",
            Some("already_redeemed") => "alreadyRedeemed",
            _ => return Err(Failure::Unreadable),
        };
        let mut result = json!({"outcome": outcome});
        if matches!(outcome, "reset" | "alreadyRedeemed") {
            let body = json!({"auth_index": account.auth_index});
            if self.management("reset-quota", Some(body)).await.is_err() {
                result["warning"] = json!(
                    "Credit redeemed, but the hub cooldown could not be cleared. Routing may resume after its cooldown expires."
                );
            }
        }
        Ok(result)
    }
}

/// UUIDv5 of the account and credit, so a retry from any T3 server redeems once.
fn redeem_request_id(account: &str, credit: &str) -> String {
    let mut input = CREDIT_REDEEM_NAMESPACE.to_vec();
    input.extend_from_slice(format!("{account}:{credit}").as_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &input);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_ref()[..16]);
    uuid::Builder::from_sha1_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// `codexPlanLabel`.
fn plan_label(plan: Option<&str>) -> Option<&'static str> {
    Some(match plan? {
        "free" => "ChatGPT Free Subscription",
        "go" => "ChatGPT Go Subscription",
        "plus" => "ChatGPT Plus Subscription",
        "pro" => "ChatGPT Pro 200 Subscription",
        "prolite" => "ChatGPT Pro 100 Subscription",
        "promax" => "ChatGPT Pro 500 Subscription",
        "self_serve_business_prolite" => "ChatGPT Business Premium Subscription",
        "team" | "self_serve_business_usage_based" | "business" => "ChatGPT Business Subscription",
        "ent26" | "enterprise_cbp_automation" | "enterprise_cbp_usage_based" | "enterprise" => {
            "ChatGPT Enterprise Subscription"
        }
        "edu" | "edu_plus" | "edu_pro" => "ChatGPT Edu Subscription",
        "unknown" => "ChatGPT Subscription",
        _ => return None,
    })
}
