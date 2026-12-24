//! `t3 status` (`cli/up.ts`): how this machine runs T3 Code and what may reach it.

use serde_json::json;

use crate::config::{ServerConfig, boolean};
use crate::secrets::SecretStore;

use super::invocation::host_cli_hint;
use super::parser::Args;
use super::service::env_file::ServiceEnv;
use super::service::manager::{Host, Service, Status};
use super::service::{base_dir_option, with_service};
use super::{Failure, Outcome, has_connect};

/// How other devices reach this machine now.
pub(super) struct Setup {
    pub service: Status,
    /// `None` in builds without T3 Connect. Off when T3 Connect revoked the link.
    pub connect: Option<bool>,
    /// T3 Connect revoked the link; `t3 connect` links again.
    pub connect_revoked: bool,
    pub lan: bool,
    /// A service from before `t3 up` keeps the local network open without saying so.
    lan_from_old_default: bool,
    pub host: Option<String>,
}

pub(super) fn read(service: &Service, config: &ServerConfig) -> Result<Setup, Failure> {
    let failed = |error: std::io::Error| Failure::error("SecretStoreReadError", error);
    let service = service.status();
    let env = ServiceEnv::read(&config.base_dir)?;
    let lan = env.get("T3CODE_LAN").filter(|value| !value.is_empty());
    let lan = lan.map(boolean).transpose().map_err(|expected| {
        Failure::error(
            "ConfigError",
            format!("SchemaError({expected}\n  at [\"T3CODE_LAN\"])"),
        )
    })?;
    let secrets = SecretStore::new(config.secrets_dir());
    let revoked = has_connect() && secrets.get("cloud-link-revoked").map_err(failed)?.is_some();
    let connect = if has_connect() {
        let desired = secrets.get("cloud-cli-desired-link").map_err(failed)?;
        let tunnel = secrets.get("cloud-endpoint-runtime-config");
        // The server starts no tunnel for a publish-only link, even with an old tunnel's settings.
        let on = match desired {
            Some(mode) => mode != b"publish_only",
            None => tunnel.map_err(failed)?.is_some(),
        };
        Some(on && !revoked)
    } else {
        None
    };
    // Another home's service does not read this home's service.env.
    let serves_this_home = service.installed && service.other_base_dir.is_none();
    let host = env.get("T3CODE_HOST").map(str::to_owned);
    Ok(Setup {
        connect,
        connect_revoked: revoked,
        lan: lan.unwrap_or(serves_this_home),
        lan_from_old_default: lan.is_none() && serves_this_home && host.is_none(),
        host,
        service,
    })
}

fn row(label: &str, value: &str) -> String {
    format!("  {label:<15}{value}")
}

pub(super) fn format(setup: &Setup, base_dir: Option<&str>) -> String {
    let service = &setup.service;
    // This home's access settings reach no service, so only the service is shown.
    if let Some(other) = &service.other_base_dir {
        return format!(
            "{}\n\nPass `{}` to manage it.",
            row(
                "Service",
                &format!("installed for another T3 home · {other}")
            ),
            base_dir_option(other)
        );
    }
    let version = service.installed_version.as_deref();
    let mut lines = vec![row(
        "Service",
        &if !service.supported {
            "unavailable".to_owned()
        } else if service.installed {
            let version = version.unwrap_or(crate::server_version());
            format!("installed · t3@{version}")
        } else {
            "not installed".into()
        },
    )];
    if let Some(connect) = setup.connect {
        let state = if connect {
            "on · your T3 account".into()
        } else if setup.connect_revoked {
            let command = host_cli_hint("connect", base_dir, &[]);
            format!("off · link revoked. Run `{command}`.")
        } else {
            "off".into()
        };
        lines.push(row("T3 Connect", &state));
    }
    let lan = match &setup.host {
        Some(host) => format!("overridden · T3CODE_HOST={host}"),
        None if setup.lan_from_old_default => "on · kept from an older install".into(),
        None if setup.lan => "on · pairing code only".into(),
        None => "off".into(),
    };
    lines.push(row("Local network", &lan));
    if setup.host.is_none() && setup.lan {
        lines.push(
            "\nAnyone on your LAN or tailnet can reach the port. A pairing code is the only lock."
                .into(),
        );
    }
    if setup.lan_from_old_default {
        let command = host_cli_hint("up", base_dir, &["--no-lan"]);
        lines.push(format!(
            "Older installs keep LAN access on. Turn it off: `{command}`."
        ));
    }
    lines.join("\n")
}

pub fn status(args: &Args) -> Outcome {
    let base_dir = args.owned("base-dir");
    with_service(base_dir.clone(), &Host::this(), |service, config| {
        let setup = read(service, config)?;
        if args.flag("json") {
            let connect = setup
                .connect
                .map(|enabled| json!({"enabled": enabled, "revoked": setup.connect_revoked}));
            let shown = json!({
                "service": {
                    "supported": setup.service.supported,
                    "installed": setup.service.installed,
                    "installedVersion": setup.service.installed_version,
                    "otherBaseDir": setup.service.other_base_dir,
                },
                "connect": connect,
                "lan": {
                    "enabled": setup.lan,
                    "inheritedDefault": setup.lan_from_old_default,
                    "hostOverride": setup.host,
                },
            });
            println!("{shown:#}");
            return Ok(());
        }
        println!("This machine\n{}", format(&setup, base_dir.as_deref()));
        if setup.service.other_base_dir.is_none() {
            let command = host_cli_hint("up", base_dir.as_deref(), &[]);
            println!("\nChange access: `{command}`.");
        }
        Ok(())
    })
}
