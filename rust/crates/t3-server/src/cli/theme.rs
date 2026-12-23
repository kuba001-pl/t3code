//! `t3 theme` (`cli/theme.ts`): shows and sets the environment's theme, with or without a server.

use std::path::Path;

use serde_json::json;

use crate::mcp::tools::theme::{BUILT_IN, is_theme_id, published_themes, theme_ids};
use crate::mcp_oauth::js_trim;
use crate::workspace::paths;

use super::parser::Args;
use super::settings::{SettingsFile, state_dir};
use super::theme_publish::{INVALID_ID, publish};
use super::{Failure, Outcome};

/// Web and desktop cannot resolve the mobile default, and mobile does not follow this setting.
const MOBILE_DEFAULT: &str = "t3-code";

fn has_json_suffix(path: &str) -> bool {
    path.get(path.len().wrapping_sub(5)..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".json"))
}

fn set_default(settings: &SettingsFile, theme_id: &str) -> Outcome {
    // The time lets clients apply the same theme again.
    let set_at = crate::time::now_iso();
    settings.update(|settings| {
        settings.insert("defaultTheme".into(), json!(theme_id));
        settings.insert("defaultThemeSetAt".into(), json!(set_at));
    })
}

fn set(args: &Args) -> Outcome {
    let argument = args.argument("theme").unwrap_or_default();
    let mut target = paths::expand_home(js_trim(argument));
    if target.is_empty() {
        return Err(Failure::error(
            "ThemeTargetMissingError",
            "Provide a theme id or file, or run `t3 theme clear` to remove the theme.",
        ));
    }
    let settings = SettingsFile::of(args)?;
    let themes = state_dir(args)?.join("themes");
    // A bare theme ID must not publish a file of that name that happens to be here.
    if has_json_suffix(&target) || target.contains(['/', '\\']) || target.starts_with('~') {
        // Spaces belong to the path when the argument names a file as typed.
        let typed = paths::expand_home(argument);
        if Path::new(&typed).is_file() {
            target = typed;
        }
        if !Path::new(&target).exists() {
            return Err(Failure::error(
                "ThemeFileUnreadableError",
                format_args!("Could not read {target}."),
            ));
        }
        settings.read()?;
        let published = publish(&themes, &target, args.text("id"))?;
        if let Err(failure) = set_default(&settings, &published.theme_id) {
            published.revert();
            return Err(failure);
        }
        let theme_id = published.keep();
        println!("Published {target} as \"{theme_id}\" and set it as the environment theme.\n");
        return Ok(());
    }
    if args.text("id").is_some() {
        return Err(Failure::error(
            "ThemeIdFlagUnusedError",
            format_args!(
                "--id names a theme file's published id, but \"{target}\" is a theme id, not a file."
            ),
        ));
    }
    if !is_theme_id(&target) {
        return Err(Failure::error(
            "ThemeIdInvalidError",
            format_args!("\"{target}\" {INVALID_ID}."),
        ));
    }
    let mut known: Vec<String> = BUILT_IN
        .iter()
        .filter(|id| **id != MOBILE_DEFAULT)
        .map(|id| (*id).to_owned())
        .collect();
    known.extend(theme_ids(&published_themes(&themes)));
    known.sort();
    if !known.contains(&target) {
        return Err(Failure::error(
            "ThemeIdUnknownError",
            format_args!(
                "No theme named \"{target}\". Available: {}. Publish one by passing a theme file \
                 instead of an id.",
                known.join(", ")
            ),
        ));
    }
    set_default(&settings, &target)?;
    println!(
        "Environment theme set to \"{target}\" in {}.\n",
        settings.0.display()
    );
    Ok(())
}

fn clear(args: &Args) -> Outcome {
    let settings = SettingsFile::of(args)?;
    settings.update(|settings| {
        settings.shift_remove("defaultTheme");
        settings.shift_remove("defaultThemeSetAt");
    })?;
    println!("Environment theme cleared in {}.\n", settings.0.display());
    Ok(())
}

fn show(args: &Args) -> Outcome {
    let settings = SettingsFile::of(args)?.read()?;
    let themes = state_dir(args)?.join("themes");
    let mut published = theme_ids(&published_themes(&themes));
    published.sort();
    match settings
        .get("defaultTheme")
        .and_then(|theme| theme.as_str())
    {
        Some(theme) if !theme.is_empty() => println!("Environment theme: \"{theme}\".\n"),
        _ => println!("Environment theme: not set.\n"),
    }
    if published.is_empty() {
        println!(
            "Published themes: none (publish into {}).\n",
            themes.display()
        );
    } else {
        println!("Published themes: {}.\n", published.join(", "));
    }
    Ok(())
}

pub fn run(command: &str, args: &Args) -> Outcome {
    match command {
        "set" => set(args),
        "clear" => clear(args),
        "show" => show(args),
        _ => Err(Failure::Help(Vec::new())),
    }
}
