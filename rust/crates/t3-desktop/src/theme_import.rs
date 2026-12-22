//! Reading theme files (`apps/web/src/vscodeThemeImport.ts`): T3 Code's own and VS Code's, whose
//! workbench colours become a palette and whose token colours become its syntax styles.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::theme::Appearance;
use crate::theme_palette::{self as palette, color, mode_key};

const NAME_LIMIT: usize = 48;

#[derive(Clone, Copy)]
struct Rgba {
    r: f64,
    g: f64,
    b: f64,
    a: f64,
}

const BLACK: Rgba = Rgba {
    r: 0.,
    g: 0.,
    b: 0.,
    a: 1.,
};

/// `color(display-p3 …)` and `color(srgb …)`, the only functions VS Code themes use.
fn color_function(value: &str) -> Option<Rgba> {
    static FORM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^color\(\s*(display-p3|srgb)\s+([^)]+)\)$").expect("pattern")
    });
    let parts = FORM.captures(value)?;
    let (channels, alpha) = match parts[2].split_once('/') {
        Some((channels, alpha)) => (channels.to_owned(), Some(alpha.trim().to_owned())),
        None => (parts[2].to_owned(), None),
    };
    let number = |text: &str| -> Option<f64> {
        match text.strip_suffix('%') {
            Some(percent) => percent.parse::<f64>().ok().map(|value| value / 100.),
            None => text.parse().ok(),
        }
    };
    let channels = channels
        .split_whitespace()
        .map(number)
        .collect::<Option<Vec<_>>>()?;
    let [red, green, blue] = channels[..] else {
        return None;
    };
    let a = match alpha {
        Some(alpha) => number(&alpha)?.clamp(0., 1.),
        None => 1.,
    };
    if parts[1].eq_ignore_ascii_case("srgb") {
        return Some(Rgba {
            r: red * 255.,
            g: green * 255.,
            b: blue * 255.,
            a,
        });
    }
    let linear = |value: f64| {
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    let encoded = |value: f64| {
        let value = value.clamp(0., 1.);
        255. * if value <= 0.003_130_8 {
            value * 12.92
        } else {
            1.055 * value.powf(1. / 2.4) - 0.055
        }
    };
    let (red, green, blue) = (linear(red), linear(green), linear(blue));
    Some(Rgba {
        r: encoded(1.224_940_176_280_5 * red - 0.224_940_176_280_5 * green),
        g: encoded(-0.042_056_961_239 * red + 1.042_056_961_239 * green),
        b: encoded(
            -0.019_637_554_764_3 * red - 0.078_636_065_501_2 * green + 1.098_273_620_265_6 * blue,
        ),
        a,
    })
}

fn parse_color(value: &str) -> Option<Rgba> {
    let text = value.trim();
    if text.starts_with("color(") {
        return color_function(text);
    }
    let digits = text.strip_prefix('#').unwrap_or(text);
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let wide: String = match digits.len() {
        3 | 4 => digits.chars().flat_map(|c| [c, c]).collect(),
        6 | 8 => digits.to_owned(),
        _ => return None,
    };
    let channel = |at: usize| {
        wide.get(at..at + 2)
            .and_then(|pair| u8::from_str_radix(pair, 16).ok())
            .map(f64::from)
    };
    Some(Rgba {
        r: channel(0)?,
        g: channel(2)?,
        b: channel(4)?,
        a: channel(6).map_or(1., |alpha| alpha / 255.),
    })
}

fn to_hex(color: Rgba) -> String {
    let channel = |value: f64| value.round().clamp(0., 255.) as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        channel(color.r),
        channel(color.g),
        channel(color.b)
    )
}

/// VS Code's translucent overlays, composited: a theme's roles are opaque.
fn flatten(color: Rgba, base: Rgba) -> String {
    let mix = |over: f64, under: f64| over * color.a + under * (1. - color.a);
    to_hex(Rgba {
        r: mix(color.r, base.r),
        g: mix(color.g, base.g),
        b: mix(color.b, base.b),
        a: 1.,
    })
}

fn luminance(color: Rgba) -> f64 {
    let channel = |value: f64| {
        let ratio = value / 255.;
        if ratio <= 0.03928 {
            ratio / 12.92
        } else {
            ((ratio + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
}

/// The channels of a hex or a palette's own `oklch()` colour.
fn channels(value: &str) -> Rgba {
    palette::to_hex(value)
        .as_deref()
        .and_then(parse_color)
        .unwrap_or(BLACK)
}

fn contrast(first: &str, second: &str) -> f64 {
    let (a, b) = (luminance(channels(first)), luminance(channels(second)));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn stands_apart(first: &str, second: &str) -> bool {
    contrast(first, second) >= 1.1
}

/// Token types and the TextMate scopes that stand for them, tried in order. An unmatched subtype
/// such as `keyword.import` inherits its parent's style.
const SYNTAX_SCOPES: [(&str, &[&str]); 28] = [
    ("comment", &["comment"]),
    ("string", &["string"]),
    ("string.escape", &["constant.character.escape"]),
    ("string.regex", &["string.regexp"]),
    ("number", &["constant.numeric"]),
    (
        "boolean",
        &["constant.language.boolean", "constant.language"],
    ),
    ("constant", &["variable.other.constant", "constant"]),
    ("keyword", &["keyword.control", "keyword", "storage"]),
    ("keyword.declaration", &["storage.type", "storage"]),
    ("keyword.import", &["keyword.control.import"]),
    ("operator", &["keyword.operator"]),
    ("function", &["entity.name.function", "support.function"]),
    (
        "type",
        &["entity.name.type", "entity.name.class", "support.type"],
    ),
    ("variable", &["variable.other.readwrite", "variable"]),
    ("variable.parameter", &["variable.parameter"]),
    ("variable.special", &["variable.language"]),
    (
        "property",
        &["variable.other.property", "support.type.property-name"],
    ),
    ("punctuation", &["punctuation"]),
    ("tag", &["entity.name.tag"]),
    ("attribute", &["entity.other.attribute-name"]),
    ("namespace", &["entity.name.namespace"]),
    ("title", &["markup.heading"]),
    ("emphasis", &["markup.italic"]),
    ("emphasis.strong", &["markup.bold"]),
    ("link_uri", &["markup.underline.link"]),
    ("text.literal", &["markup.inline.raw"]),
    ("diff.plus", &["markup.inserted"]),
    ("diff.minus", &["markup.deleted"]),
];

/// `parseTokenColors`.
fn token_colors(rules: &Value, canvas: Rgba, foreground: Option<String>) -> Option<Value> {
    static SELECTOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.-]*$").expect("pattern"));
    // Tokens carry no parent scopes, so descendant and exclusion selectors never match.
    let rules: Vec<(Vec<&str>, &Value)> = rules
        .as_array()?
        .iter()
        .filter(|rule| rule["settings"].is_object())
        .map(|rule| {
            let scopes: Vec<&str> = match &rule["scope"] {
                Value::String(scopes) => scopes.split(',').collect(),
                Value::Array(scopes) => scopes.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            let selectors = scopes
                .into_iter()
                .map(str::trim)
                .filter(|scope| SELECTOR.is_match(scope))
                .collect();
            (selectors, &rule["settings"])
        })
        .collect();
    // TextMate precedence: the longest matching selector wins, then the later rule.
    let lookup = |scope: &str, key: &str| {
        let (mut value, mut depth) = (None, 0);
        for (selectors, settings) in &rules {
            let Some(setting) = settings.get(key) else {
                continue;
            };
            for selector in selectors {
                let matches = scope
                    .strip_prefix(selector)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
                let segments = selector.split('.').count();
                if matches && segments >= depth {
                    depth = segments;
                    value = Some(setting);
                }
            }
        }
        value.and_then(Value::as_str)
    };
    let mut syntax = Map::new();
    for (token, scopes) in SYNTAX_SCOPES {
        for scope in scopes {
            let mut style = Map::new();
            if let Some(color) = lookup(scope, "foreground").and_then(parse_color) {
                style.insert("color".into(), Value::from(flatten(color, canvas)));
            }
            if let Some(font) = lookup(scope, "fontStyle") {
                if font.is_empty() {
                    style.insert("font_style".into(), Value::from("normal"));
                    style.insert("font_weight".into(), Value::from(400));
                }
                if font.split_whitespace().any(|word| word == "italic") {
                    style.insert("font_style".into(), Value::from("italic"));
                }
                if font.split_whitespace().any(|word| word == "bold") {
                    style.insert("font_weight".into(), Value::from(700));
                }
            }
            if !style.is_empty() {
                syntax.insert(token.into(), Value::Object(style));
                break;
            }
        }
    }
    if syntax.is_empty() {
        return None;
    }
    // Unscoped code takes the editor's text colour, as it does in VS Code.
    if let Some(foreground) = foreground {
        syntax.insert("foreground".into(), json!({"color": foreground}));
    }
    Some(Value::Object(syntax))
}

/// JSON with comments and trailing commas, as VS Code writes it.
pub fn jsonc(source: &str) -> Option<Value> {
    let mut text = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    // A comma waits for what follows: before a closing bracket it is dropped.
    let mut comma = false;
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            text.push(c);
            continue;
        }
        if c == '/' {
            match chars.next()? {
                '/' => while chars.next_if(|c| !matches!(c, '\n' | '\r')).is_some() {},
                '*' => {
                    let mut last = ' ';
                    loop {
                        let next = chars.next()?;
                        if last == '*' && next == '/' {
                            break;
                        }
                        last = next;
                    }
                }
                _ => return None,
            }
            continue;
        }
        if comma && !matches!(c, '}' | ']') {
            text.push(',');
        }
        comma = false;
        match c {
            ',' => {
                let after_value = text
                    .trim_end()
                    .ends_with(|last: char| !matches!(last, '[' | '{' | ',' | ':'));
                if !after_value {
                    return None;
                }
                comma = true;
            }
            '"' => {
                text.push(c);
                while let Some(c) = chars.next() {
                    text.push(c);
                    if c == '\\' {
                        text.push(chars.next()?);
                    } else if c == '"' {
                        break;
                    }
                }
            }
            c => text.push(c),
        }
    }
    if comma {
        return None;
    }
    serde_json::from_str(&text).ok()
}

pub fn is_vs_code(value: &Value) -> bool {
    value.is_object()
        && value["version"].as_f64() != Some(1.)
        && (value["colors"]
            .as_object()
            .is_some_and(|colors| colors.keys().any(|key| key.contains('.')))
            || value["tokenColors"].is_array())
}

/// `parseThemeImport`: a theme file's text as a theme.
pub fn parse(source: &str) -> Result<Value, String> {
    let invalid = "That theme file is not valid JSON.";
    let value = jsonc(source).ok_or(invalid)?;
    if is_vs_code(&value) {
        parse_vs_code(&value)
    } else {
        palette::parse_file(&serde_json::from_str(source).map_err(|_| invalid)?)
    }
}

pub fn humanize(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains(char::is_whitespace) || !trimmed.contains(['-', '_', '.']) {
        return trimmed.to_owned();
    }
    trimmed
        .split(['-', '_', '.'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut rest = word.chars();
            rest.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(rest).collect()
            })
        })
        .collect::<Vec<String>>()
        .join(" ")
}

fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The first 48 characters, never cutting one that is drawn as a unit.
pub fn truncate(value: &str) -> &str {
    let mut taken = 0;
    for (at, grapheme) in value.grapheme_indices(true) {
        taken += length(grapheme);
        if taken > NAME_LIMIT {
            return &value[..at];
        }
    }
    value
}

/// `parseVsCodeThemeFile`.
pub fn parse_vs_code(value: &Value) -> Result<Value, String> {
    if !value.is_object() {
        return Err("Theme files must contain a JSON object.".into());
    }
    let one = |key: &str| value["colors"][key].as_str().and_then(parse_color);
    let pick = |keys: &[&str]| keys.iter().find_map(|key| one(key));
    let over = |base: Rgba, keys: &[&str]| pick(keys).map(|color| flatten(color, base));

    let canvas = pick(&["editor.background", "editorPane.background"]).ok_or(
        "That VS Code theme has no \"editor.background\" color, so there is nothing to build a palette from.",
    )?;
    let kind = value["type"].as_str().map(str::to_ascii_lowercase);
    let appearance = match kind.as_deref() {
        Some("light" | "hc-light") => Appearance::Light,
        Some("dark" | "hc-black") => Appearance::Dark,
        _ if luminance(canvas) < 0.179 => Appearance::Dark,
        _ => Appearance::Light,
    };
    let standard = palette::standard(appearance);
    let canvas_hex = to_hex(canvas);
    let raised = over(canvas, &["editorWidget.background", "dropdown.background"]);
    let visible = |candidate: &str| {
        stands_apart(candidate, &canvas_hex)
            && raised
                .as_deref()
                .is_none_or(|raised| stands_apart(candidate, raised))
    };
    let accent = [
        "focusBorder",
        "button.background",
        "textLink.foreground",
        "activityBarBadge.background",
        "progressBar.background",
        "badge.background",
    ]
    .iter()
    .filter_map(|key| one(key))
    .map(|color| (color, flatten(color, canvas)))
    .find(|(_, hex)| visible(hex));
    let (accent_color, accent) = accent.unwrap_or_else(|| {
        let stock = palette::to_hex(color(&standard, "accent")).unwrap_or_default();
        let hex = [stock.as_str(), "#ffffff", "#000000"]
            .into_iter()
            .find(|candidate| visible(candidate))
            .unwrap_or(&stock)
            .to_owned();
        (channels(&hex), hex)
    });
    let derived = palette::vivid(
        appearance,
        &canvas_hex,
        &flatten(
            Rgba {
                a: 0.2,
                ..accent_color
            },
            canvas,
        ),
    );
    let made = |role: &str| color(&derived, role).to_owned();

    let readable = |surface: &str, fallback: &str, keys: &[&str]| {
        let base = channels(surface);
        if let Some(own) = over(base, keys)
            && contrast(&own, surface) >= 4.5
        {
            return own;
        }
        if contrast(fallback, surface) >= 4.5 {
            return fallback.to_owned();
        }
        if luminance(base) < 0.179 {
            "#ffffff".into()
        } else {
            "#000000".into()
        }
    };
    // Status colours also fill buttons with white text, so a dim one is lightened along its hue.
    // One hidden in the canvas has no hue to keep: the derived colour stands in.
    let status = |role: &str, keys: &[&str]| {
        let base = over(canvas, keys)
            .filter(|own| stands_apart(own, &canvas_hex))
            .unwrap_or_else(|| made(role));
        palette::readable_on(&base, &canvas_hex, 4.5)
    };

    let sidebar = over(canvas, &["sideBar.background", "activityBar.background"])
        .unwrap_or_else(|| made("sidebar"));
    let terminal = over(canvas, &["terminal.background", "panel.background"])
        .unwrap_or_else(|| made("terminalBackground"));
    let surface_raised = raised.clone().unwrap_or_else(|| made("surfaceRaised"));
    // Checked tracks use the action, so it comes before the unchecked input role.
    let action = over(canvas, &["button.background"])
        .filter(|button| stands_apart(button, &canvas_hex) && stands_apart(button, &surface_raised))
        .unwrap_or_else(|| accent.clone());
    let apart =
        |candidate: &str| stands_apart(candidate, &canvas_hex) && stands_apart(candidate, &action);
    let input = ["input.background", "input.border"]
        .iter()
        .filter_map(|key| over(canvas, &[key]))
        .find(|candidate| apart(candidate))
        .or_else(|| {
            [
                made("input"),
                made("surfaceRaised"),
                color(&standard, "input").to_owned(),
                "#000000".into(),
                "#ffffff".into(),
            ]
            .into_iter()
            .find(|candidate| apart(candidate))
        })
        .unwrap_or_else(|| "#808080".into());
    let found = over(canvas, &["editor.findMatchHighlightBackground"])
        .unwrap_or_else(|| made("searchMatchBackground"));
    let found_active = over(canvas, &["editor.findMatchBackground"])
        .unwrap_or_else(|| made("searchMatchActiveBackground"));

    let (side, term) = (channels(&sidebar), channels(&terminal));
    let own =
        |base: Rgba, role: &str, keys: &[&str]| over(base, keys).unwrap_or_else(|| made(role));
    let roles = [
        (
            "text",
            readable(
                &canvas_hex,
                &made("text"),
                &["editor.foreground", "foreground"],
            ),
        ),
        (
            "textMuted",
            readable(
                &canvas_hex,
                &made("textMuted"),
                &["descriptionForeground", "disabledForeground"],
            ),
        ),
        (
            "surface",
            own(canvas, "surface", &["editorWidget.background"]),
        ),
        (
            "surfaceOverlay",
            own(
                canvas,
                "surfaceOverlay",
                &[
                    "menu.background",
                    "quickInput.background",
                    "dropdown.background",
                ],
            ),
        ),
        (
            "border",
            own(
                canvas,
                "border",
                &["panel.border", "editorGroup.border", "contrastBorder"],
            ),
        ),
        (
            "placeholder",
            readable(
                &surface_raised,
                &made("placeholder"),
                &["input.placeholderForeground"],
            ),
        ),
        (
            "error",
            status("error", &["editorError.foreground", "errorForeground"]),
        ),
        ("warning", status("warning", &["editorWarning.foreground"])),
        (
            "accentSurface",
            own(
                canvas,
                "accentSurface",
                &["list.activeSelectionBackground", "list.hoverBackground"],
            ),
        ),
        (
            "codeBackground",
            own(canvas, "codeBackground", &["textCodeBlock.background"]),
        ),
        (
            "searchMatchForeground",
            readable(
                &found,
                &made("searchMatchForeground"),
                &[
                    "editor.findMatchHighlightForeground",
                    "editor.foreground",
                    "foreground",
                ],
            ),
        ),
        (
            "searchMatchActiveForeground",
            readable(
                &found_active,
                &made("searchMatchActiveForeground"),
                &[
                    "editor.findMatchForeground",
                    "editor.foreground",
                    "foreground",
                ],
            ),
        ),
        (
            "sidebarForeground",
            readable(
                &sidebar,
                &made("sidebarForeground"),
                &["sideBar.foreground"],
            ),
        ),
        (
            "sidebarBorder",
            own(side, "sidebarBorder", &["sideBar.border"]),
        ),
        (
            "sidebarRowHover",
            own(side, "sidebarRowHover", &["list.hoverBackground"]),
        ),
        (
            "sidebarRowActive",
            own(
                side,
                "sidebarRowActive",
                &["list.inactiveSelectionBackground", "list.hoverBackground"],
            ),
        ),
        (
            "sidebarRowSelected",
            own(
                side,
                "sidebarRowSelected",
                &["list.activeSelectionBackground"],
            ),
        ),
        (
            "terminalForeground",
            readable(
                &terminal,
                &made("terminalForeground"),
                &["terminal.foreground"],
            ),
        ),
        (
            "terminalCursor",
            own(
                term,
                "terminalCursor",
                &["terminalCursor.foreground", "editorCursor.foreground"],
            ),
        ),
        (
            "terminalSelection",
            own(
                term,
                "terminalSelection",
                &["terminal.selectionBackground", "editor.selectionBackground"],
            ),
        ),
        (
            "terminalScrollbar",
            own(term, "terminalScrollbar", &["scrollbarSlider.background"]),
        ),
        (
            "messageActionForeground",
            readable(
                &action,
                &made("messageActionForeground"),
                &["button.foreground"],
            ),
        ),
        (
            "accentForeground",
            readable(&accent, &made("accentForeground"), &["button.foreground"]),
        ),
        ("focus", accent.clone()),
        ("accent", accent),
        ("messageAction", action),
        ("canvas", canvas_hex.clone()),
        ("surfaceRaised", surface_raised),
        ("input", input),
        ("searchMatchBackground", found),
        ("searchMatchActiveBackground", found_active),
        ("sidebar", sidebar),
        ("terminalBackground", terminal),
    ];
    let mut colors = derived;
    for (role, value) in roles {
        colors.insert(role.into(), Value::from(value));
    }

    let name = [&value["displayName"], &value["name"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(|name| truncate(&humanize(name)).to_owned())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| "VS Code theme".into());
    let id = palette::id_from_name(&name);
    let mut file = json!({
        "version": 1,
        "name": name,
        "appearance": mode_key(appearance),
        "colors": colors,
    });
    if palette::RESERVED.contains(&id.as_str()) {
        file["id"] = Value::from(format!("{id}-vscode"));
    }
    let foreground = over(canvas, &["editor.foreground", "foreground"]);
    if let Some(syntax) = token_colors(&value["tokenColors"], canvas, foreground) {
        file["syntax"] = json!({ mode_key(appearance): syntax });
    }
    palette::parse_file(&file)
}

pub fn label(theme: &Value) -> &str {
    theme["label"].as_str().unwrap_or_default()
}

fn id(theme: &Value) -> &str {
    theme["id"].as_str().unwrap_or_default()
}

type PairedId<'a> = &'a dyn Fn(&Value, &Value) -> String;

/// `pairVsCodeThemes`: a light and a dark theme of one name become one theme with both modes.
pub fn pair(themes: Vec<Value>, paired_id: Option<PairedId>) -> Vec<Value> {
    static APPEARANCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?-u:\b)(?:light|dark)(?-u:\b)").expect("pattern"));
    let stem = |label: &str| {
        APPEARANCE
            .replace_all(label, " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    struct Group {
        key: String,
        light: Vec<Value>,
        dark: Vec<Value>,
        order: usize,
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut sorted: Vec<(usize, Value)> = Vec::new();
    for (order, theme) in themes.into_iter().enumerate() {
        let key = stem(label(&theme));
        if palette::modes(&theme).len() != 1
            || key == label(&theme)
            || !key.bytes().any(|b| b.is_ascii_alphanumeric())
        {
            sorted.push((order, theme));
            continue;
        }
        let at = groups
            .iter()
            .position(|group| group.key == key)
            .unwrap_or_else(|| {
                groups.push(Group {
                    key,
                    light: Vec::new(),
                    dark: Vec::new(),
                    order,
                });
                groups.len() - 1
            });
        if theme["appearance"] == "light" {
            groups[at].light.push(theme);
        } else {
            groups[at].dark.push(theme);
        }
    }
    for group in groups {
        if let ([light], [dark]) = (&group.light[..], &group.dark[..])
            // One stylesheet serves both modes, so conflicting CSS stays as two themes.
            && (light.get("css").is_none()
                || dark.get("css").is_none()
                || light["css"] == dark["css"])
        {
            let mut syntax = Map::new();
            for theme in [light, dark] {
                syntax.extend(theme["syntax"].as_object().cloned().unwrap_or_default());
            }
            let mut file = json!({
                "version": 1,
                "name": group.key,
                "appearance": "light",
                "colors": light["colors"],
                "variants": {"dark": dark["colors"]},
                "syntax": syntax,
            });
            if let Some(css) = light.get("css").or_else(|| dark.get("css")) {
                file["css"] = css.clone();
            }
            if let Some(paired_id) = paired_id {
                file["id"] = Value::from(paired_id(light, dark));
            }
            if let Ok(theme) = palette::parse_file(&file) {
                sorted.push((group.order, theme));
                continue;
            }
        }
        sorted.extend(
            group
                .light
                .into_iter()
                .chain(group.dark)
                .map(|theme| (group.order, theme)),
        );
    }
    sorted.sort_by_key(|(order, _)| *order);
    sorted.into_iter().map(|(_, theme)| theme).collect()
}

/// `numberedThemeName`: `label` cut until `suffix` fits and still shows in the id.
pub fn numbered(label: &str, suffix: &str) -> String {
    let suffix_id = palette::id_from_name(suffix);
    let mut base: Vec<&str> = label.graphemes(true).collect();
    while !base.is_empty() {
        let joined = base.concat();
        let stem = joined.trim_end();
        let name = format!("{stem}{suffix}");
        let id = palette::id_from_name(&name);
        if length(&name) <= NAME_LIMIT
            && id.rsplit('-').next() == Some(suffix_id.as_str())
            && id != palette::id_from_name(stem)
        {
            return name;
        }
        base.pop();
    }
    suffix.trim_start().to_owned()
}

/// `name` without its extension.
pub fn file_stem(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !extension.is_empty() => stem,
        _ => name,
    }
}

/// `resolveThemeLabelCollisions`: themes that would share an id take their file's name, then a
/// number.
pub fn resolve_collisions(entries: Vec<(Value, Option<String>)>) -> Vec<Value> {
    let rename = |theme: &Value, name: &str| palette::rename(theme, truncate(name)).ok();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (theme, _) in &entries {
        *counts.entry(id(theme).to_owned()).or_default() += 1;
    }
    let relabelled: Vec<Value> = entries
        .into_iter()
        .map(|(theme, source)| {
            if counts[id(&theme)] < 2 {
                return theme;
            }
            source
                .as_deref()
                .map(file_stem)
                .filter(|stem| !stem.is_empty())
                .map(humanize)
                .filter(|name| name.to_lowercase() != label(&theme).to_lowercase())
                .and_then(|name| rename(&theme, &name))
                .unwrap_or(theme)
        })
        .collect();
    let inputs: HashSet<String> = relabelled
        .iter()
        .map(|theme| id(theme).to_owned())
        .collect();
    let mut seen = HashSet::new();
    relabelled
        .into_iter()
        .map(|theme| {
            if seen.insert(id(&theme).to_owned()) {
                return theme;
            }
            (2..100)
                .find_map(|suffix| {
                    let name = numbered(label(&theme), &format!(" {suffix}"));
                    rename(&theme, &name).filter(|candidate| {
                        !inputs.contains(id(candidate)) && seen.insert(id(candidate).to_owned())
                    })
                })
                .unwrap_or(theme)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Colours within one 8-bit step, everything else exact.
    fn assert_same(ours: &Value, web: &Value, at: &str) {
        match (ours, web) {
            (Value::Object(a), Value::Object(b)) => {
                let keys = |map: &Map<String, Value>| {
                    let mut keys: Vec<_> = map.keys().cloned().collect();
                    keys.sort();
                    keys
                };
                assert_eq!(keys(a), keys(b), "{at}");
                for (key, value) in b {
                    assert_same(&a[key], value, &format!("{at}.{key}"));
                }
            }
            (Value::Array(a), Value::Array(b)) => {
                assert_eq!(a.len(), b.len(), "{at}");
                for (index, value) in b.iter().enumerate() {
                    assert_same(&a[index], value, &format!("{at}[{index}]"));
                }
            }
            (Value::String(a), Value::String(b)) if b.starts_with("oklch(") => {
                let (x, y) = (channels(a), channels(b));
                let near = [(x.r, y.r), (x.g, y.g), (x.b, y.b)]
                    .iter()
                    .all(|(x, y)| (x - y).abs() <= 1.);
                assert!(near, "{at}: {a} is not the web's {b}");
            }
            _ => assert_eq!(ours, web, "{at}"),
        }
    }

    /// `theme_import_golden.json` is the web importer's answer for each input.
    #[test]
    fn files_import_as_the_web_imports_them() {
        let golden: Value =
            serde_json::from_str(include_str!("theme_import_golden.json")).expect("golden");
        for case in golden["files"].as_array().expect("files") {
            let source = case["source"].as_str().expect("source");
            match parse(source) {
                Ok(theme) => assert_same(&theme, &case["theme"], source),
                Err(message) => assert_eq!(Value::from(message), case["error"], "{source}"),
            }
        }
        let batch: Vec<_> = golden["batch"]["files"]
            .as_array()
            .expect("batch")
            .iter()
            .map(|file| {
                let theme = parse(file["source"].as_str().expect("source")).expect("theme");
                (theme, file["name"].as_str().map(str::to_owned))
            })
            .collect();
        let ours = Value::Array(pair(resolve_collisions(batch), None));
        assert_same(&ours, &golden["batch"]["themes"], "batch");
    }

    #[test]
    fn comments_and_trailing_commas_are_read() {
        let value = jsonc("{ // one\n \"a\": [1, 2, /* , */ ], \"b\": \"//,}\", }");
        assert_eq!(value, Some(json!({"a": [1, 2], "b": "//,}"})));
        for broken in ["[,]", "{\"a\": 1,,}", "[1] /*", "{},"] {
            assert_eq!(jsonc(broken), None, "{broken}");
        }
    }
}
