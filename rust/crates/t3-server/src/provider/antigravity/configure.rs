//! What a session runs with: its model and thinking level (`AntigravityAcpSupport.ts`).

use serde_json::{Value, json};

use super::super::acp::AcpError;
use super::super::acp_flavor::Configurer;
use super::super::lock;
use super::card::{DEFAULT_MODEL, legacy_family, select_options, thinking_option};

/// `applyAntigravityAcpModelSelection`: a saved selection is never replaced by the default a cold
/// resume returns. `default_model` is what the default alias stands for. Returns the listed model
/// the session runs now.
pub(super) async fn apply_model(
    session: &Configurer<'_>,
    model: &str,
    default_model: Option<&str>,
) -> Result<Option<String>, AcpError> {
    let options = lock(session.state).config_options.clone();
    let config = options.iter().find(|option| option["id"] == "model");
    let current = config
        .filter(|config| config["type"] == "select")
        .and_then(|config| config["currentValue"].as_str());
    let listed: Vec<&str> = select_options(config.unwrap_or(&Value::Null))
        .into_iter()
        .filter_map(|option| option["value"].as_str())
        .collect();
    let is_explicit = !model.is_empty() && model != DEFAULT_MODEL;
    let resolved = if is_explicit {
        Some(model)
    } else {
        // A 1.3 id also sets a thinking level, so the alias selects the family the picker shows.
        default_model
            .and_then(|default| {
                let own = listed.iter().find(|listed| **listed == default);
                own.copied().or_else(|| legacy_family(&listed, default))
            })
            .or(current)
    };
    let owned = |model: Option<&str>| Ok(model.map(str::to_owned));
    let Some(resolved) = resolved.filter(|resolved| is_explicit || Some(*resolved) != current)
    else {
        return owned(current);
    };
    if listed.contains(&resolved) {
        session.set_option("model", json!(resolved), false).await?;
        return owned(Some(resolved));
    }
    if let Some(family) = legacy_family(&listed, resolved) {
        session.set_option("model", json!(resolved), false).await?;
        return owned(Some(family));
    }
    Err(AcpError::Rpc {
        code: -32602,
        message: format!(
            "Antigravity model '{resolved}' is unavailable for this Google account. Select an available model."
        ),
        data: Value::Null,
    })
}

/// The saved thinking level, where the session's model offers it. One the agent refuses is left.
pub(super) async fn apply_thinking(
    session: &Configurer<'_>,
    saved: &[Value],
) -> Result<(), AcpError> {
    let options = lock(session.state).config_options.clone();
    let Some(thinking) = thinking_option(&options) else {
        return Ok(());
    };
    let picked = saved.iter().find(|option| option["id"] == thinking["id"]);
    let Some(level) = picked.and_then(|option| option["value"].as_str()) else {
        return Ok(());
    };
    let offered = select_options(thinking);
    if !offered.iter().any(|option| option["value"] == level) {
        return Ok(());
    }
    let id = thinking["id"].as_str().unwrap_or_default();
    match session.set_option(id, json!(level), false).await {
        Err(AcpError::Rpc { code: -32602, .. }) => Ok(()),
        answer => answer,
    }
}
