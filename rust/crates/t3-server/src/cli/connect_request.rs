//! `t3 connect --for` and `t3 connect request` (`cli/connectRequest.ts`).

use serde_json::{Value, json};

use crate::cloud::host_request::{self, HostRequest, HostRequestError};
use crate::cloud::public_config;

use super::connect::{Cloud, Install};
use super::invocation::host_cli_hint;
use super::parser::Args;
use super::service::manager::{Host, InstallOptions};
use super::service::{reconcile, service_of};
use super::{Failure, Outcome};

const ALREADY_LINKED: &str = "This machine is already linked to T3 Connect. Nothing changed.";

fn user(message: impl Into<String>) -> Failure {
    Failure::User(message.into())
}

/// What scripts and agents read: neither a secret nor the full address.
fn to_json(record: &HostRequest) -> Value {
    json!({
        "requestId": record.request_id,
        "status": record.status,
        "code": record.code(),
        "for": record.masked_address,
        "expiresAt": record.expires_at,
        "lastError": record.last_error,
    })
}

/// `ADDRESS_PATTERN`: `^[^\s@]+@[^\s@]+\.[^\s@]+$`.
fn is_address(text: &str) -> bool {
    let Some((name, domain)) = text.split_once('@') else {
        return false;
    };
    let last = domain.char_indices().next_back().map_or(0, |(at, _)| at);
    !name.is_empty()
        && !domain.contains('@')
        && !text.contains(|c: char| c.is_whitespace() && c != '\u{85}' || c == '\u{feff}')
        && domain
            .char_indices()
            .any(|(at, c)| c == '.' && at > 0 && at < last)
}

/// `ensureBackgroundServer`: what will finish the link once this command is gone.
async fn background_server(cloud: &Cloud, base_dir: Option<&str>) -> String {
    let serve = host_cli_hint("serve", base_dir, &[]);
    let host = Host::this();
    let service = service_of(&cloud.home.config, &host);
    if !service.status().supported {
        return format!(
            "No background service on this machine. Keep `{serve}` running so it can link after approval."
        );
    }
    let options = InstallOptions {
        allow_downgrade: false,
        start: true,
    };
    match reconcile(&service, &cloud.home.config, options).await {
        Ok(_) => "Background service running.".into(),
        Err(Failure::User(message) | Failure::Error { message, .. }) => {
            format!("Background service not ready: {message} Start `{serve}` to finish linking.")
        }
        Err(_) => format!("Background service not ready. Start `{serve}` to finish linking."),
    }
}

/// `t3 connect --for <email>`: files a request and ends. The server links after the approval,
/// even across restarts.
pub async fn create(cloud: &Cloud, args: &Args, address: &str) -> Outcome {
    cloud.require_allowed()?;
    let json = args.flag("json");
    let base_dir = args.text("base-dir");
    let address = crate::mcp_oauth::js_trim(address);
    if !is_address(address) {
        return Err(user("Enter a valid email address."));
    }
    let secrets = &cloud.connect.secrets;
    let failed = |error: std::io::Error| Failure::error("SecretStoreError", error);
    // An existing link stays; giving it up is a choice of its own.
    if host_request::is_linked(secrets).map_err(failed)? {
        if json {
            println!(
                "{}",
                json!({"status": "already_linked", "message": ALREADY_LINKED})
            );
        } else {
            println!("{ALREADY_LINKED}");
        }
        return Ok(());
    }
    cloud.relay_client(Install::Silently).await?;
    let relay_url = public_config::relay_url()
        .ok_or_else(|| user("T3 Connect is unavailable in this build."))?;
    let reported = host_request::reported(crate::server_version());
    let record = cloud.host()?.create(&relay_url, address, &reported).await?;
    let service = background_server(cloud, base_dir).await;
    if json {
        let mut shown = to_json(&record);
        shown["service"] = json!(service);
        println!("{shown:#}");
        return Ok(());
    }
    let check = host_cli_hint("connect request status", base_dir, &[]);
    println!(
        "Asked to add this machine to the T3 account for {}.\n\n  Verification code  {}\n  Expires            {}\n\nOn a device signed in to that account, open T3 Connect, check that the code matches, and add the machine.\nIt connects by itself after approval, even after a restart. This command can exit now.\n{service}\nCheck: `{check}`",
        record.masked_address,
        record.code(),
        record.expires_at,
    );
    Ok(())
}

fn saved(cloud: &Cloud) -> Result<HostRequest, Failure> {
    host_request::read(&cloud.connect.secrets)
        .map_err(|error| Failure::error("SecretStoreError", error))?
        .ok_or_else(|| user("No T3 Connect request on this machine."))
}

fn describe(record: &HostRequest) -> String {
    let error = record
        .last_error
        .as_deref()
        .filter(|error| !error.is_empty());
    match (record.status.as_str(), error) {
        ("pending", Some(error)) => format!("Waiting for approval. Last check: {error}"),
        ("pending", None) => "Waiting for approval.".into(),
        ("approved", Some(error)) => {
            format!("Approved. Linking failed and will retry: {error}")
        }
        ("approved", None) => "Approved. Linking now.".into(),
        ("linked", _) => "Linked. This machine is on T3 Connect.".into(),
        ("cancelled", Some(error)) => format!("Cancelled. {error}"),
        ("cancelled", None) => "Cancelled.".into(),
        (status, _) => {
            let (first, rest) = status.split_at(status.len().min(1));
            let next = record
                .last_error
                .as_deref()
                .unwrap_or("Run `t3 connect --for <email>` to ask again.");
            format!("{}{rest}. {next}", first.to_uppercase())
        }
    }
}

pub fn status(cloud: &Cloud, args: &Args) -> Outcome {
    // The server keeps the record current; only that it expired is worked out here.
    let mut record = saved(cloud)?;
    if record.is_active() && record.expires_at <= crate::time::now_iso() {
        record.status = "expired".into();
        record.last_error = None;
    }
    if args.flag("json") {
        println!("{:#}", to_json(&record));
        return Ok(());
    }
    println!(
        "T3 Connect request for {}\n  Status             {}\n  Verification code  {}\n  Expires            {}",
        record.masked_address,
        describe(&record),
        record.code(),
        record.expires_at
    );
    Ok(())
}

pub async fn cancel(cloud: &Cloud, args: &Args) -> Outcome {
    let mut record = saved(cloud)?;
    if record.is_active() {
        let status = match cloud.host()?.cancel(&record).await {
            Ok(view) => view.status,
            Err(HostRequestError::Refused {
                status: Some(status),
                ..
            }) => status,
            Err(HostRequestError::Refused { code, .. }) if code == "host_request_not_found" => {
                "expired".into()
            }
            Err(error) => return Err(error.into()),
        };
        if status == "linked" {
            // The approval is used up; the server finishes the link.
            record.status = status;
        } else {
            let secrets = &cloud.connect.secrets;
            let change = |record: &mut HostRequest| record.status = status;
            let next = host_request::update(secrets, &record.request_id, change)
                .await
                .map_err(|error| Failure::error("SecretStoreError", error))?;
            record = next.unwrap_or(record);
        }
    }
    if args.flag("json") {
        println!("{:#}", to_json(&record));
    } else if record.status == "cancelled" {
        println!("Request cancelled. It cannot be approved now.");
    } else {
        println!("The request was already {}.", record.status);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_needs_a_name_and_a_dotted_domain() {
        for address in ["a@b.c", "you+x@mail.example.com", "a@..b"] {
            assert!(is_address(address), "{address}");
        }
        for text in ["", "a", "a@b", "@b.c", "a@.c", "a@b.", "a@b@c.d", "a b@c.d"] {
            assert!(!is_address(text), "{text}");
        }
    }
}
