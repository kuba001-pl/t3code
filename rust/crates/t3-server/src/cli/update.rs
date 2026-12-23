//! `t3 update` (`cli/update.ts`): the checks before it asks for releases. The releases themselves
//! are Node runtimes under the service launcher, which this build cannot switch to.

use serde_json::Value;

use super::home;
use super::parser::Args;
use super::service::manager::{Host, compare_versions, is_exact_version};
use super::service::service_of;
use super::{Failure, Outcome};
use crate::host::managed_policy;

fn channel_of(version: &str) -> &'static str {
    static NAMED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^[^-+]+-(nightly|preview)\.\d{8}\.\d+$").expect("channel pattern")
    });
    match NAMED.captures(version).map(|found| found[1] == *"nightly") {
        Some(true) => "nightly",
        Some(false) => "preview",
        None => "stable",
    }
}

/// `managedUpdateRefusal`.
fn refusal(document: &Value, channel: &str) -> Option<String> {
    let updates = document["limits"].get("updates")?;
    let organization = document["organization"].as_str().unwrap_or_default();
    let managed = format!("{organization} manages T3 Code updates.");
    if updates["mode"] == "off" {
        return Some(managed);
    }
    (updates["allowNightly"] == false && channel != "stable")
        .then(|| format!("{managed} Only stable releases can be installed."))
}

pub fn run(args: &Args) -> Outcome {
    let failed = |reason: String| Err(Failure::error("CliUpdateError", reason));
    let config = home::config(args)?;
    let policy = managed_policy::load(&managed_policy::path())
        .map_err(|message| Failure::error("ManagedPolicyFileError", message))?;
    let current = crate::server_version();
    let requested = args.argument("version");
    let channel = match requested {
        Some(version) => channel_of(version),
        None => args.text("channel").unwrap_or(channel_of(current)),
    };
    if let Some(reason) = policy.and_then(|policy| refusal(&policy.document, channel)) {
        return failed(reason);
    }
    if let Some(version) = requested {
        if !is_exact_version(version) {
            return failed(format!("'{version}' is not an exact t3 version."));
        }
        let host = Host::this();
        let status = service_of(&config, &host).status();
        let service = status
            .installed_version
            .filter(|_| status.installed && status.other_base_dir.is_none());
        if version == current && service.is_none() {
            println!("t3 is already on {version} ({channel}).");
            return Ok(());
        }
        let newest = service
            .filter(|service| compare_versions(service, current).is_gt())
            .unwrap_or_else(|| current.to_owned());
        if !args.flag("allow-downgrade") && compare_versions(version, &newest).is_lt() {
            return failed(format!(
                "t3@{version} is older than the installed {newest}. Pass --allow-downgrade to install it anyway."
            ));
        }
    }
    failed("This build of T3 Code cannot update itself. Nothing was changed.".into())
}
