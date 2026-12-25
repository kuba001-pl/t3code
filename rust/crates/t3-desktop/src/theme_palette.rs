//! Theme colours and custom themes (`apps/web/src/themePalette.ts`): the guided palette built
//! from two colours, what each edited colour carries with it, and the saved theme library.

use gpui_kit::App;
use serde_json::{Map, Value, json};

use crate::i18n::t;
use crate::settings::store;
use crate::theme::{Appearance, THEMES};

/// `ThemeColors`: a role's literal CSS colour.
pub type Colors = Map<String, Value>;

const STORE_KEY: &str = "customThemes";
fn css_too_long() -> String {
    tr!(
        "Theme CSS must be text of {max} characters or fewer.",
        max = 100_000
    )
}

pub const RESERVED: [&str; 13] = [
    "system",
    "light",
    "dark",
    "t3-chat",
    "grove",
    "ocean",
    "ember",
    "iris",
    "t3-chat-dark",
    "t3-grove",
    "t3-ocean",
    "t3-ember",
    "t3-iris",
];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rgb {
    r: f64,
    g: f64,
    b: f64,
}

#[derive(Clone, Copy, Debug)]
struct Oklch {
    l: f64,
    c: f64,
    h: f64,
}

const fn rgb(r: f64, g: f64, b: f64) -> Rgb {
    Rgb { r, g, b }
}

const LIGHT_INK: Rgb = rgb(255., 250., 255.);
const DARK_INK: Rgb = rgb(36., 21., 35.);
const WHITE: Rgb = rgb(255., 255., 255.);
const BLACK: Rgb = rgb(0., 0., 0.);

pub fn mode_key(appearance: Appearance) -> &'static str {
    match appearance {
        Appearance::Dark => "dark",
        Appearance::Light => "light",
    }
}

fn channel_to_linear(channel: f64) -> f64 {
    let c = channel / 255.;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_channel(channel: f64) -> f64 {
    let c = if channel <= 0.003_130_8 {
        channel * 12.92
    } else {
        1.055 * channel.powf(1. / 2.4) - 0.055
    };
    (c.clamp(0., 1.) * 255.).round()
}

fn rgb_to_oklch(color: Rgb) -> Oklch {
    linear_to_oklch([color.r, color.g, color.b].map(channel_to_linear))
}

fn linear_to_oklch([r, g, b]: [f64; 3]) -> Oklch {
    let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
    let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
    let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
    let a = 1.977_998_495_1 * l - 2.428_592_205 * m + 0.450_593_709_9 * s;
    let bb = 0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766 * s;
    oklab_to_oklch(
        0.210_454_255_3 * l + 0.793_617_785 * m - 0.004_072_046_8 * s,
        a,
        bb,
    )
}

fn oklab_to_oklch(l: f64, a: f64, b: f64) -> Oklch {
    Oklch {
        l,
        c: a.hypot(b),
        h: b.atan2(a).to_degrees(),
    }
}

type Matrix = [[f64; 3]; 3];

fn transform(matrix: &Matrix, [x, y, z]: [f64; 3]) -> [f64; 3] {
    matrix.map(|[a, b, c]| a * x + b * y + c * z)
}

/// The conversions of `culori`, which the web parses theme colours with.
const XYZ65_TO_LINEAR: Matrix = [
    [
        3.240_969_941_904_522_6,
        -1.537_383_177_570_094,
        -0.498_610_760_293_003_4,
    ],
    [
        -0.969_243_636_280_879_6,
        1.875_967_501_507_720_2,
        0.041_555_057_407_175_59,
    ],
    [
        0.055_630_079_696_993_66,
        -0.203_976_958_888_976_52,
        1.056_971_514_242_878_6,
    ],
];
const XYZ50_TO_LINEAR: Matrix = [
    [
        3.134_135_956_995_870_7,
        -1.617_386_332_161_253_8,
        -0.490_661_946_008_353_2,
    ],
    [
        -0.978_795_502_912_089,
        1.916_254_567_259_524,
        0.033_442_731_161_319_49,
    ],
    [
        0.071_955_379_884_116_77,
        -0.228_976_826_415_832_2,
        1.405_386_058_324_125,
    ],
];
const P3_TO_XYZ65: Matrix = [
    [
        0.486_570_948_648_216,
        0.265_667_693_169_093,
        0.198_217_285_234_362_5,
    ],
    [
        0.228_974_564_069_748_7,
        0.691_738_521_836_506_2,
        0.079_286_914_093_745,
    ],
    [0., 0.045_113_381_858_902_6, 1.043_944_368_900_976],
];
const REC2020_TO_XYZ65: Matrix = [
    [
        0.636_958_048_301_291_1,
        0.144_616_903_586_208_3,
        0.168_880_975_164_172_1,
    ],
    [
        0.262_700_212_011_267,
        0.677_998_071_518_870_8,
        0.059_301_716_469_862,
    ],
    [0., 0.028_072_693_049_087_4, 1.060_985_057_710_790_9],
];

fn lab_to_oklch(l: f64, a: f64, b: f64) -> Oklch {
    let decode = |v: f64| {
        let cube = v.powi(3);
        if cube > 216. / 24_389. {
            cube
        } else {
            (116. * v - 16.) / (24_389. / 27.)
        }
    };
    let y = (l + 16.) / 116.;
    let white = [0.3457 / 0.3585, 1., (1. - 0.3457 - 0.3585) / 0.3585];
    let xyz = [a / 500. + y, y, y - b / 200.].map(decode);
    let xyz = [xyz[0] * white[0], xyz[1] * white[1], xyz[2] * white[2]];
    linear_to_oklch(transform(&XYZ50_TO_LINEAR, xyz))
}

/// The fully saturated colour of a hue, each channel 0 to 1.
fn pure_hue(degrees: f64) -> [f64; 3] {
    [0., 8., 4.].map(|offset| {
        let k = (offset + degrees / 30.).rem_euclid(12.);
        0.5 - (k - 3.).min(9. - k).clamp(-1., 1.) / 2.
    })
}

/// `color(<space> …)`.
fn color_space(space: &str, parts: [f64; 3]) -> Option<Oklch> {
    let decoded = || parts.map(|channel| channel_to_linear(channel * 255.));
    let linear = match space {
        "srgb" => decoded(),
        "srgb-linear" => parts,
        "display-p3" => transform(&XYZ65_TO_LINEAR, transform(&P3_TO_XYZ65, decoded())),
        "rec2020" => {
            let linear = parts.map(|v| {
                if v.abs() < 0.018_053_968_510_807 * 4.5 {
                    v / 4.5
                } else {
                    let alpha = 1.099_296_826_809_44;
                    ((v.abs() + alpha - 1.) / alpha).powf(1. / 0.45).copysign(v)
                }
            });
            transform(&XYZ65_TO_LINEAR, transform(&REC2020_TO_XYZ65, linear))
        }
        "xyz" | "xyz-d65" => transform(&XYZ65_TO_LINEAR, parts),
        "xyz-d50" => transform(&XYZ50_TO_LINEAR, parts),
        _ => return None,
    };
    Some(linear_to_oklch(linear))
}

fn oklch_to_linear(color: Oklch) -> [f64; 3] {
    let (sin, cos) = color.h.to_radians().sin_cos();
    let (a, b) = (color.c * cos, color.c * sin);
    let l = (color.l + 0.396_337_777_4 * a + 0.215_803_757_3 * b).powi(3);
    let m = (color.l - 0.105_561_345_8 * a - 0.063_854_172_8 * b).powi(3);
    let s = (color.l - 0.089_484_177_5 * a - 1.291_485_548 * b).powi(3);
    [
        4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s,
        -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s,
        -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701 * s,
    ]
}

/// `mapThemeOklchToSrgbGamut`: chroma lowered until the colour is an sRGB one.
fn into_gamut(color: Oklch) -> Oklch {
    let fits = |c: f64| {
        oklch_to_linear(Oklch { c, ..color })
            .iter()
            .all(|channel| (-0.0001..=1.0001).contains(channel))
    };
    if fits(color.c) {
        return color;
    }
    let resolution = 0.000_001_f64;
    let steps = (color.c.max(resolution).log2() - resolution.log2())
        .ceil()
        .max(1.) as usize;
    let (mut low, mut high) = (0., color.c);
    for _ in 0..steps {
        let mid = (low + high) / 2.;
        if fits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    Oklch { c: low, ..color }
}

fn oklch_to_rgb(color: Oklch) -> Rgb {
    let [r, g, b] = oklch_to_linear(into_gamut(color)).map(linear_to_channel);
    rgb(r, g, b)
}

/// CSS `oklch(l c h)`.
pub fn oklch(l: f64, c: f64, h: f64) -> gpui_kit::Hsla {
    let Rgb { r, g, b } = oklch_to_rgb(Oklch { l, c, h });
    let [r, g, b] = [r, g, b].map(|channel| (channel / 255.) as f32);
    gpui_kit::Rgba { r, g, b, a: 1. }.into()
}

/// `color-mix(in oklab, a amount, b)` of opaque colours.
pub fn mix_oklab(a: gpui_kit::Hsla, b: gpui_kit::Hsla, amount: f64) -> gpui_kit::Hsla {
    let lab = |color: gpui_kit::Hsla| {
        let color = color.to_rgb();
        let channels = [color.r, color.g, color.b];
        let Oklch { l, c, h } =
            linear_to_oklch(channels.map(|channel| channel_to_linear(f64::from(channel) * 255.)));
        let (sin, cos) = h.to_radians().sin_cos();
        [l, c * cos, c * sin]
    };
    let (a, b) = (lab(a), lab(b));
    let part = |at: usize| a[at] * amount + b[at] * (1. - amount);
    let Oklch { l, c, h } = oklab_to_oklch(part(0), part(1), part(2));
    oklch(l, c, h)
}

fn trimmed(value: f64, precision: usize) -> String {
    let text = format!("{value:.precision$}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    match text {
        "" | "-0" => "0".into(),
        text => text.into(),
    }
}

fn format_oklch(color: Oklch, alpha: f64) -> String {
    let hue = if color.c < 0.000_000_5 {
        0.
    } else {
        color.h.rem_euclid(360.)
    };
    let body = format!(
        "{} {} {}",
        trimmed(color.l, 6),
        trimmed(color.c, 6),
        trimmed(hue, 3)
    );
    if alpha < 1. {
        format!("oklch({body} / {})", trimmed(alpha, 4))
    } else {
        format!("oklch({body})")
    }
}

fn number(text: &str, percent_of: f64) -> Option<f64> {
    if text.eq_ignore_ascii_case("none") {
        return Some(0.);
    }
    let value = match text.strip_suffix('%') {
        Some(percent) => percent.parse::<f64>().ok()? / 100. * percent_of,
        None => text.parse::<f64>().ok()?,
    };
    value.is_finite().then_some(value)
}

fn hue(text: &str) -> Option<f64> {
    for (unit, degrees) in [
        ("deg", 1.),
        ("grad", 0.9),
        ("rad", 180. / std::f64::consts::PI),
        ("turn", 360.),
    ] {
        if let Some(value) = text.strip_suffix(unit) {
            return number(value, 0.).map(|value| value * degrees);
        }
    }
    number(text, 360.)
}

/// `parseThemeColor`: a literal CSS colour.
fn parse(value: &str) -> Option<(Oklch, f64)> {
    let text = value.trim();
    if let Some(digits) = text.strip_prefix('#') {
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let wide: String = match digits.len() {
            3 | 4 => digits.chars().flat_map(|c| [c, c]).collect(),
            6 | 8 => digits.to_owned(),
            _ => return None,
        };
        let channel = |at: usize| {
            u8::from_str_radix(&wide[at..at + 2], 16)
                .ok()
                .map(f64::from)
        };
        let color = rgb(channel(0)?, channel(2)?, channel(4)?);
        let alpha = if wide.len() == 8 {
            channel(6)? / 255.
        } else {
            1.
        };
        return Some((rgb_to_oklch(color), alpha));
    }
    let lower = text.to_ascii_lowercase();
    if let Some(hex) = include_str!("../assets/settings/named-colors.txt")
        .lines()
        .find_map(|line| line.strip_prefix(lower.as_str())?.strip_prefix(' '))
    {
        return parse(&format!("#{hex}"));
    }
    let (name, body) = lower.strip_suffix(')')?.split_once('(')?;
    let mut parts: Vec<&str> = body
        .split(|c: char| c.is_whitespace() || c == ',' || c == '/')
        .filter(|part| !part.is_empty())
        .collect();
    let space = (name.trim() == "color" && !parts.is_empty()).then(|| parts.remove(0));
    let [first, second, third, rest @ ..] = parts.as_slice() else {
        return None;
    };
    let alpha = match rest {
        [] => 1.,
        [alpha] => number(alpha, 1.)?.clamp(0., 1.),
        _ => return None,
    };
    let color = match name.trim() {
        "oklch" => Oklch {
            l: number(first, 1.)?.clamp(0., 1.),
            c: number(second, 0.4)?.max(0.),
            h: hue(third)?,
        },
        "oklab" => oklab_to_oklch(
            number(first, 1.)?,
            number(second, 0.4)?,
            number(third, 0.4)?,
        ),
        "rgb" | "rgba" => rgb_to_oklch(rgb(
            number(first, 255.)?,
            number(second, 255.)?,
            number(third, 255.)?,
        )),
        "hsl" | "hsla" => {
            let (s, l) = (number(second, 100.)? / 100., number(third, 100.)? / 100.);
            let spread = s * (1. - (2. * l - 1.).abs());
            let [r, g, b] = pure_hue(hue(first)?).map(|v| (l + spread * (v - 0.5)) * 255.);
            rgb_to_oklch(rgb(r, g, b))
        }
        "hwb" => {
            let (w, b) = (number(second, 100.)? / 100., number(third, 100.)? / 100.);
            let sum = (w + b).max(1.);
            let (w, b) = (w / sum, b / sum);
            let [r, g, b] = pure_hue(hue(first)?).map(|v| (v * (1. - w - b) + w) * 255.);
            rgb_to_oklch(rgb(r, g, b))
        }
        "lab" => lab_to_oklch(
            number(first, 100.)?,
            number(second, 125.)?,
            number(third, 125.)?,
        ),
        "lch" => {
            let (sin, cos) = hue(third)?.to_radians().sin_cos();
            let chroma = number(second, 150.)?;
            lab_to_oklch(number(first, 100.)?, chroma * cos, chroma * sin)
        }
        "color" => color_space(
            space?,
            [number(first, 1.)?, number(second, 1.)?, number(third, 1.)?],
        )?,
        _ => return None,
    };
    Some((color, alpha))
}

pub fn is_color(value: &str) -> bool {
    parse(value).is_some()
}

fn canonical(value: &str) -> Option<String> {
    parse(value).map(|(color, alpha)| format_oklch(color, alpha))
}

/// `themeColorToHex`: `#rrggbb`, or `#rrggbbaa` when it is translucent.
pub fn to_hex(value: &str) -> Option<String> {
    let (color, alpha) = parse(value)?;
    let Rgb { r, g, b } = oklch_to_rgb(color);
    let mut hex = format!("#{:02x}{:02x}{:02x}", r as u8, g as u8, b as u8);
    if alpha < 1. {
        hex.push_str(&format!("{:02x}", (alpha * 255.).round() as u8));
    }
    Some(hex)
}

/// A colour in OKLab, which CSS gradients are drawn in.
pub fn oklab(value: &str) -> [f32; 3] {
    let Some((color, _)) = parse(value) else {
        return [0.; 3];
    };
    let (sin, cos) = color.h.to_radians().sin_cos();
    [
        color.l as f32,
        (color.c * cos) as f32,
        (color.c * sin) as f32,
    ]
}

/// The sRGB channels, 0 to 1, of an OKLab colour.
pub fn oklab_to_srgb([l, a, b]: [f32; 3]) -> [f32; 3] {
    let (a, b) = (f64::from(a), f64::from(b));
    let color = Oklch {
        l: f64::from(l),
        c: a.hypot(b),
        h: b.atan2(a).to_degrees(),
    };
    oklch_to_linear(color).map(|channel| (linear_to_channel(channel) / 255.) as f32)
}

fn rgb_of(value: &str, fallback: Rgb) -> Rgb {
    parse(value).map_or(fallback, |(color, _)| oklch_to_rgb(color))
}

fn css(color: Rgb) -> String {
    format_oklch(rgb_to_oklch(color), 1.)
}

fn css_oklch(color: Oklch) -> String {
    format_oklch(into_gamut(color), 1.)
}

fn mix(base: Rgb, overlay: Rgb, amount: f64) -> Rgb {
    let channel = |a: f64, b: f64| a + (b - a) * amount;
    rgb(
        channel(base.r, overlay.r),
        channel(base.g, overlay.g),
        channel(base.b, overlay.b),
    )
}

fn luminance(color: Rgb) -> f64 {
    let linear = |channel: f64| {
        let c = channel / 255.;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
}

/// At luminance 0.179, black and white text have equal contrast.
fn is_dark(color: Rgb) -> bool {
    luminance(color) < 0.179
}

fn contrast(a: Rgb, b: Rgb) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `solveOklchLightness`: moves only the lightness until the colour reads on `against`.
fn solve_lightness(base: Oklch, against: Rgb, minimum: f64, lighter: bool) -> Oklch {
    let reads = |l: f64| contrast(oklch_to_rgb(Oklch { l, ..base }), against) >= minimum;
    if reads(base.l) {
        return base;
    }
    let (mut low, mut high) = if lighter { (base.l, 1.) } else { (0., base.l) };
    for _ in 0..18 {
        let mid = (low + high) / 2.;
        if reads(mid) == lighter {
            high = mid;
        } else {
            low = mid;
        }
    }
    Oklch {
        l: if lighter { high } else { low },
        ..base
    }
}

fn readable_ink(background: Rgb) -> Rgb {
    let (light, dark) = (
        contrast(background, LIGHT_INK),
        contrast(background, DARK_INK),
    );
    if light.max(dark) >= 4.5 {
        if light >= dark { LIGHT_INK } else { DARK_INK }
    } else if contrast(background, WHITE) >= contrast(background, BLACK) {
        WHITE
    } else {
        BLACK
    }
}

/// `readableThemeText` at full softening: the ink nearest `background` that still reads.
fn softened(background: Rgb, ink: Rgb, minimum: f64) -> Rgb {
    let mut readable = ink;
    let (mut lower, mut upper) = (0., 1.);
    for _ in 0..12 {
        let amount = (lower + upper) / 2.;
        let candidate = mix(ink, background, amount);
        if contrast(candidate, background) >= minimum {
            readable = candidate;
            lower = amount;
        } else {
            upper = amount;
        }
    }
    readable
}

fn muted_ink(background: Rgb, ink: Rgb) -> Rgb {
    let target = if is_dark(background) { 5.082 } else { 4.705 };
    softened(background, ink, target)
}

fn put(colors: &mut Colors, role: &str, value: String) {
    colors.insert(role.into(), Value::String(value));
}

/// `getStandardThemeColors`: the stock theme's roles.
pub fn standard(appearance: Appearance) -> Colors {
    static STANDARD: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../assets/settings/standard-themes.json"))
            .expect("standard-themes.json")
    });
    canonical_colors(
        STANDARD[mode_key(appearance)]
            .as_object()
            .expect("standard theme"),
    )
    .unwrap_or_default()
}

/// `decodeThemeColors`, or the role that is no colour.
fn canonical_colors(colors: &Colors) -> Result<Colors, String> {
    colors
        .iter()
        .map(|(role, value)| {
            let color = value.as_str().and_then(canonical).ok_or_else(|| {
                tr!("The color for \"{role}\" must be a literal CSS color such as oklch(0.62 0.2 280).", role)
            })?;
            Ok((role.clone(), Value::String(color)))
        })
        .collect()
}

pub fn color<'a>(colors: &'a Colors, role: &str) -> &'a str {
    colors.get(role).and_then(Value::as_str).unwrap_or_default()
}

fn default_canvas(appearance: Appearance) -> Rgb {
    match appearance {
        Appearance::Dark => rgb(24., 15., 27.),
        Appearance::Light => rgb(250., 245., 250.),
    }
}

const DEFAULT_ACCENT: Rgb = rgb(168., 67., 112.);

/// `createVividThemeColors`: a whole palette from a background and an accent.
pub fn vivid(appearance: Appearance, background: &str, accent_value: &str) -> Colors {
    let canvas_rgb = rgb_of(background, default_canvas(appearance));
    let accent_rgb = rgb_of(accent_value, DEFAULT_ACCENT);
    let canvas = rgb_to_oklch(canvas_rgb);
    let accent = rgb_to_oklch(accent_rgb);
    let dark = is_dark(canvas_rgb);
    let pick = |on_dark: f64, on_light: f64| if dark { on_dark } else { on_light };
    let hue = if accent.c < 0.02 { canvas.h } else { accent.h };
    let tint = (accent.c * 0.22).clamp(0.008, 0.045);
    let step = pick(1., -1.);
    let at = |delta: f64, chroma: f64| Oklch {
        l: (canvas.l + step * delta).clamp(0.05, 0.98),
        c: chroma,
        h: hue,
    };
    let share = |limit: f64, part: f64| (accent.c * part).min(limit);
    let ink = Oklch {
        l: pick(0.95, 0.2),
        c: share(0.035, 0.25),
        h: hue,
    };
    let text = oklch_to_rgb(solve_lightness(ink, canvas_rgb, 7., dark));
    let on = |surface: Oklch| css_oklch(solve_lightness(ink, oklch_to_rgb(surface), 4.6, dark));
    let action = Oklch {
        l: (accent.l + pick(0.06, -0.02)).clamp(0.35, 0.85),
        c: (accent.c * 0.9).max(0.06),
        h: (hue + 50.) % 360.,
    };
    let action_rgb = oklch_to_rgb(action);
    let sidebar = at(0.045, tint * 1.4);
    let raised = at(0.05, tint);
    let secondary = at(pick(0.1, 0.06), share(0.09, 0.5));
    let muted = at(pick(0.06, 0.04), share(0.06, 0.35));
    let accent_surface = at(pick(0.13, 0.08), share(0.11, 0.55));
    let message = at(pick(0.16, 0.1), share(0.13, 0.6));
    let update_surface = at(pick(0.14, 0.09), share(0.12, 0.55));
    let found = oklch_to_rgb(at(0.22, accent.c.min(0.12)));
    let found_active = oklch_to_rgb(at(0.4, accent.c.min(0.18)));
    let muted_text = css(muted_ink(canvas_rgb, text));

    let mut colors = default_colors(appearance);
    status_colors(&mut colors, canvas_rgb);
    for role in ["canvas", "chrome", "toolbar", "terminalBackground"] {
        put(&mut colors, role, css(canvas_rgb));
    }
    for role in [
        "toolbarForeground",
        "toolbarControlForeground",
        "text",
        "codeForeground",
        "terminalForeground",
    ] {
        put(&mut colors, role, css(text));
    }
    for role in ["textMuted", "secondaryLabel", "iconMuted"] {
        put(&mut colors, role, muted_text.clone());
    }
    for role in ["focus", "accent", "update", "terminalCursor"] {
        put(&mut colors, role, css(accent_rgb));
    }
    for (role, surface) in [
        ("toolbarBorder", at(pick(0.14, 0.1), share(0.08, 0.4))),
        ("toolbarControl", at(pick(0.09, 0.05), tint * 1.3)),
        ("toolbarControlHover", at(pick(0.14, 0.09), tint * 1.6)),
        ("surface", at(0.015, tint)),
        ("surfaceRaised", raised),
        ("surfaceOverlay", at(0.075, tint)),
        ("border", at(pick(0.16, 0.12), share(0.07, 0.35))),
        ("input", at(pick(0.21, 0.16), share(0.08, 0.4))),
        ("secondary", secondary),
        ("muted", muted),
        ("updateSurface", update_surface),
        ("accentSurface", accent_surface),
        ("messageSurface", message),
        (
            "messageActionHover",
            Oklch {
                l: action.l + pick(0.06, -0.06),
                ..action
            },
        ),
        ("codeBackground", at(0.035, tint * 0.8)),
        ("sidebar", sidebar),
        ("sidebarControlSurface", at(pick(0.1, 0.07), tint * 1.5)),
        ("sidebarRowHover", at(pick(0.08, 0.06), share(0.08, 0.45))),
        ("sidebarRowActive", at(pick(0.12, 0.09), share(0.1, 0.55))),
        ("sidebarRowSelected", at(pick(0.14, 0.1), share(0.11, 0.6))),
        ("sidebarBorder", at(pick(0.17, 0.12), share(0.08, 0.4))),
        ("terminalSelection", at(pick(0.18, 0.12), share(0.12, 0.55))),
        ("terminalScrollbar", at(pick(0.22, 0.16), tint)),
        ("terminalScrollbarHover", at(pick(0.3, 0.22), tint)),
    ] {
        put(&mut colors, role, css_oklch(surface));
    }
    for (role, value) in [
        ("accentForeground", css(readable_ink(accent_rgb))),
        ("secondaryForeground", on(secondary)),
        (
            "mutedForeground",
            css(softened(oklch_to_rgb(muted), text, 4.6)),
        ),
        (
            "placeholder",
            css(softened(oklch_to_rgb(raised), text, 4.6)),
        ),
        ("updateForeground", on(update_surface)),
        ("accentSurfaceForeground", on(accent_surface)),
        ("messageForeground", on(message)),
        ("messageAction", css(action_rgb)),
        ("messageActionForeground", css(readable_ink(action_rgb))),
        ("searchMatchBackground", css(found)),
        ("searchMatchForeground", css(readable_ink(found))),
        ("searchMatchActiveBackground", css(found_active)),
        (
            "searchMatchActiveForeground",
            css(readable_ink(found_active)),
        ),
        ("sidebarForeground", on(sidebar)),
        (
            "sidebarMutedForeground",
            css(muted_ink(oklch_to_rgb(sidebar), text)),
        ),
    ] {
        put(&mut colors, role, value);
    }
    colors
}

/// `getDefaultThemeColors`: T3 Chat's, which fill the roles a theme file leaves out.
fn default_colors(appearance: Appearance) -> Colors {
    THEMES["themes"][0]["modes"][mode_key(appearance)]
        .as_object()
        .and_then(|colors| canonical_colors(colors).ok())
        .unwrap_or_default()
}

/// `standardStatusColors`.
fn status_colors(colors: &mut Colors, canvas: Rgb) {
    let dark = is_dark(canvas);
    let standard = if dark {
        [
            ("error", "#fb414a", "#ff6467"),
            ("warning", "#fe9a00", "#ffb900"),
        ]
    } else {
        [
            ("error", "#fb2c36", "#c10007"),
            ("warning", "#fe9a00", "#bb4d00"),
        ]
    };
    for (role, value, ink) in standard {
        let surface = mix(
            canvas,
            rgb_of(value, canvas),
            if dark { 0.16 } else { 0.08 },
        );
        let ink = solve_lightness(rgb_to_oklch(rgb_of(ink, canvas)), surface, 4.6, dark);
        put(colors, role, canonical(value).unwrap_or_default());
        put(colors, &format!("{role}Foreground"), css_oklch(ink));
        put(colors, &format!("{role}Surface"), css(surface));
    }
}

/// `readableThemeColorOn`: `value`, lightened or darkened until it reads on `surface`.
pub fn readable_on(value: &str, surface: &str, minimum: f64) -> String {
    let (Some((picked, _)), Some((against, _))) = (parse(value), parse(surface)) else {
        return value.to_owned();
    };
    let against = oklch_to_rgb(against);
    if contrast(oklch_to_rgb(picked), against) >= minimum {
        return value.to_owned();
    }
    let solved = oklch_to_rgb(solve_lightness(picked, against, minimum, is_dark(against)));
    format!(
        "#{:02x}{:02x}{:02x}",
        solved.r as u8, solved.g as u8, solved.b as u8
    )
}

/// `updateThemeColorFamily`: an edited colour and the roles derived from it.
pub fn update_family(appearance: Appearance, colors: &Colors, role: &str, value: &str) -> Colors {
    let mut next = colors.clone();
    let Some((picked, alpha)) = parse(value) else {
        put(&mut next, role, value.to_owned());
        return next;
    };
    let normalized = format_oklch(picked, alpha);
    let canvas = rgb_of(color(colors, "canvas"), default_canvas(appearance));
    let selected = oklch_to_rgb(picked);
    let on_canvas = mix(canvas, selected, alpha);
    let accent = rgb_of(color(colors, "accent"), DEFAULT_ACCENT);
    let dark = is_dark(canvas);
    let ink = readable_ink(on_canvas);
    let tone_on = |background: Rgb| {
        css_oklch(solve_lightness(
            picked,
            background,
            4.6,
            is_dark(background),
        ))
    };
    let same: &[&str] = match role {
        "canvas" => &["chrome", "toolbar"],
        "text" => &["toolbarForeground", "toolbarControlForeground"],
        "mutedForeground" => &[
            "textMuted",
            "placeholder",
            "secondaryLabel",
            "iconMuted",
            "sidebarMutedForeground",
        ],
        "border" => &["toolbarBorder", "sidebarBorder"],
        "secondary" => &["muted", "toolbarControl"],
        "accentSurface" => &["toolbarControlHover"],
        "accent" => &["focus", "update", "terminalCursor"],
        _ => &[],
    };
    for role in same.iter().chain([&role]) {
        put(&mut next, role, normalized.clone());
    }
    let foreground = match role {
        "secondary" => Some("secondaryForeground"),
        "accentSurface" => Some("accentSurfaceForeground"),
        "accent" => Some("accentForeground"),
        "messageAction" => Some("messageActionForeground"),
        "messageSurface" => Some("messageForeground"),
        "searchMatchBackground" => Some("searchMatchForeground"),
        "searchMatchActiveBackground" => Some("searchMatchActiveForeground"),
        "codeBackground" => Some("codeForeground"),
        "sidebar" => Some("sidebarForeground"),
        "terminalBackground" => Some("terminalForeground"),
        _ => None,
    };
    if let Some(foreground) = foreground {
        put(&mut next, foreground, css(ink));
    }
    match role {
        "accent" => {
            let surface = mix(canvas, on_canvas, if dark { 0.32 } else { 0.16 });
            put(&mut next, "updateForeground", tone_on(surface));
            put(&mut next, "updateSurface", css(surface));
        }
        "messageAction" => {
            let toward = if ink == LIGHT_INK || ink == WHITE {
                BLACK
            } else {
                WHITE
            };
            let hover = rgb_to_oklch(mix(selected, toward, 0.12));
            put(&mut next, "messageActionHover", format_oklch(hover, alpha));
        }
        "searchMatchBackground" | "searchMatchActiveBackground" => {
            put(&mut next, role, css(on_canvas));
        }
        "sidebarRowSelected" => {
            let sidebar = rgb_of(color(colors, "sidebar"), canvas);
            let on_sidebar = mix(sidebar, selected, alpha);
            put(
                &mut next,
                "sidebarRowHover",
                css(mix(sidebar, on_sidebar, 0.5)),
            );
            put(
                &mut next,
                "sidebarRowActive",
                css(mix(sidebar, on_sidebar, 0.8)),
            );
        }
        "terminalBackground" => {
            let dark = is_dark(on_canvas);
            for (role, over, on_dark, on_light) in [
                ("terminalSelection", accent, 0.35, 0.18),
                ("terminalScrollbar", ink, 0.42, 0.22),
                ("terminalScrollbarHover", ink, 0.55, 0.32),
            ] {
                let amount = if dark { on_dark } else { on_light };
                put(&mut next, role, css(mix(on_canvas, over, amount)));
            }
        }
        "error" | "warning" => {
            let surface = mix(canvas, on_canvas, if dark { 0.16 } else { 0.08 });
            put(&mut next, &format!("{role}Foreground"), tone_on(surface));
            put(&mut next, &format!("{role}Surface"), css(surface));
        }
        _ => {}
    }
    next
}

/// `themeIdFromName`.
pub fn id_from_name(name: &str) -> String {
    let label = name.trim().to_lowercase();
    let mut id = String::new();
    for c in label.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            id.push(c);
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
    }
    let id = id.trim_end_matches('-');
    if !id.is_empty() {
        return id.chars().take(48).collect();
    }
    if label.is_empty() {
        return "custom-theme".into();
    }
    // Names without ASCII letters or digits still need independent, stable ids.
    let hash = label.encode_utf16().fold(2_166_136_261_u32, |hash, unit| {
        (hash ^ u32::from(unit)).wrapping_mul(16_777_619)
    });
    let (mut rest, mut digits) = (hash, Vec::new());
    loop {
        digits.push(char::from_digit(rest % 36, 36).unwrap_or('0'));
        rest /= 36;
        if rest == 0 {
            break;
        }
    }
    format!("theme-{}", digits.iter().rev().collect::<String>())
}

/// `getCustomThemes`: the saved themes, as `ThemeDefinition`s.
pub fn custom(cx: &mut App) -> Vec<Value> {
    store::client_value(STORE_KEY, cx)
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn save_all(themes: Vec<Value>, cx: &mut App) {
    store::set_client(vec![(STORE_KEY.into(), Value::Array(themes))], cx);
}

/// `getThemeModes`.
pub fn modes(theme: &Value) -> Vec<Appearance> {
    [Appearance::Light, Appearance::Dark]
        .into_iter()
        .filter(|mode| colors_for(theme, *mode).is_some())
        .collect()
}

/// `getThemeColorsForMode`.
pub fn colors_for(theme: &Value, mode: Appearance) -> Option<Colors> {
    let key = mode_key(mode);
    if theme["appearance"] == key {
        theme["colors"].as_object().cloned()
    } else {
        theme["variants"][key].as_object().cloned()
    }
}

/// A built-in or saved theme as a `ThemeDefinition` (`getThemeDefinition`).
pub fn definition(id: &str, cx: &mut App) -> Option<Value> {
    if let Some(theme) = THEMES["themes"]
        .as_array()?
        .iter()
        .find(|theme| theme["id"] == id)
    {
        let base = theme["appearance"].as_str()?;
        let other = if base == "light" { "dark" } else { "light" };
        let mut variants = Map::new();
        if let Some(colors) = theme["modes"][other].as_object() {
            variants.insert(other.into(), Value::Object(colors.clone()));
        }
        return Some(json!({
            "id": id,
            "label": theme["label"],
            "appearance": base,
            "colors": theme["modes"][base],
            "variants": variants,
        }));
    }
    custom(cx).into_iter().find(|theme| theme["id"] == id)
}

/// What a saved theme is made of.
pub struct Draft {
    pub id: Option<String>,
    pub label: String,
    pub base: Appearance,
    pub palettes: Vec<(Appearance, Colors)>,
    /// The guided palette, still made from two colours.
    pub managed: bool,
    pub css: String,
    /// Carried over from the theme it was made from.
    pub syntax: Value,
    pub collection: Value,
}

/// `parseThemeFile` for an editor draft, with its messages.
pub fn build(draft: Draft) -> Result<Value, String> {
    let label = draft.label.trim();
    if label.is_empty() || label.chars().count() > 48 {
        return Err(t("Theme files need a name (48 characters or fewer).").into());
    }
    let id = draft.id.unwrap_or_else(|| id_from_name(label));
    if RESERVED.contains(&id.as_str()) {
        return Err(tr!("The theme id \"{id}\" is reserved.", id));
    }
    if draft.css.encode_utf16().count() > 100_000 {
        return Err(css_too_long());
    }
    let mut theme = json!({"id": id, "label": label, "appearance": mode_key(draft.base)});
    let mut variants = Map::new();
    for (mode, colors) in &draft.palettes {
        let colors = Value::Object(canonical_colors(colors)?);
        if *mode == draft.base {
            theme["colors"] = colors;
        } else {
            variants.insert(mode_key(*mode).into(), colors);
        }
    }
    if !variants.is_empty() {
        theme["variants"] = Value::Object(variants);
    }
    if draft
        .syntax
        .as_object()
        .is_some_and(|syntax| !syntax.is_empty())
    {
        theme["syntax"] = draft.syntax;
    }
    if draft.collection.is_object() {
        theme["collection"] = draft.collection;
    }
    if draft.managed {
        theme["managed"] = Value::Bool(true);
    }
    if !draft.css.is_empty() {
        theme["css"] = Value::String(draft.css);
    }
    Ok(theme)
}

/// `installCustomTheme`.
pub fn install(theme: Value, cx: &mut App) -> Result<(), String> {
    let mut themes = custom(cx);
    if themes.iter().any(|saved| saved["id"] == theme["id"]) {
        return Err(tr!(
            "A theme named \"{label}\" is already installed.",
            label = theme["label"].as_str().unwrap_or_default()
        ));
    }
    themes.push(theme);
    save_all(themes, cx);
    Ok(())
}

/// `updateCustomTheme`, dropping `retired` (a theme merged into this one) in the same write.
pub fn replace(theme: Value, retired: Option<&str>, cx: &mut App) -> Result<(), String> {
    let mut themes = custom(cx);
    let Some(slot) = themes.iter_mut().find(|saved| saved["id"] == theme["id"]) else {
        return Err(tr!(
            "The theme \"{label}\" is not installed.",
            label = theme["label"].as_str().unwrap_or_default()
        ));
    };
    *slot = theme;
    themes.retain(|saved| retired.is_none_or(|id| saved["id"] != id));
    save_all(themes, cx);
    Ok(())
}

pub fn remove(id: &str, cx: &mut App) {
    let mut themes = custom(cx);
    themes.retain(|theme| theme["id"] != id);
    save_all(themes, cx);
}

/// `parseThemeColorOverrides`.
fn overrides(value: &Value) -> Result<Colors, String> {
    let Some(colors) = value.as_object() else {
        return Err(t("Theme colors must be objects.").into());
    };
    let known = default_colors(Appearance::Dark);
    if let Some(role) = colors.keys().find(|role| !known.contains_key(*role)) {
        return Err(tr!("\"{role}\" is not a supported theme color role.", role));
    }
    if colors.is_empty() {
        return Err(t("Add at least one color role to the theme file.").into());
    }
    canonical_colors(colors)
}

fn filled(mut base: Colors, over: Colors) -> Value {
    base.extend(over);
    Value::Object(base)
}

fn parse_appearance(value: &Value) -> Option<Appearance> {
    match value.as_str()? {
        "light" => Some(Appearance::Light),
        "dark" => Some(Appearance::Dark),
        _ => None,
    }
}

fn label_from(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|label| (1..=48).contains(&label.encode_utf16().count()))
}

fn collection_from(value: &Value) -> Option<Value> {
    let id = value["id"].as_str()?;
    let named = id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".:-".contains(&b));
    let label = label_from(&value["label"])?;
    named.then(|| json!({"id": id, "label": label}))
}

/// `parseThemeSyntax`: what is no style is left out.
fn syntax_from(value: &Value) -> Option<Value> {
    let mut syntax = Map::new();
    for mode in ["light", "dark"] {
        let mut kept = Map::new();
        for (token, style) in value[mode].as_object().into_iter().flatten() {
            let mut fields = Map::new();
            if let Some(color) = style["color"].as_str()
                && matches!(color.len(), 7 | 9)
                && color.starts_with('#')
                && color[1..].bytes().all(|b| b.is_ascii_hexdigit())
            {
                fields.insert("color".into(), Value::from(color));
            }
            if matches!(style["font_style"].as_str(), Some("italic" | "normal")) {
                fields.insert("font_style".into(), style["font_style"].clone());
            }
            if matches!(style["font_weight"].as_u64(), Some(400 | 700)) {
                fields.insert("font_weight".into(), style["font_weight"].clone());
            }
            if !fields.is_empty() {
                kept.insert(token.clone(), Value::Object(fields));
            }
        }
        if !kept.is_empty() {
            syntax.insert(mode.into(), Value::Object(kept));
        }
    }
    (!syntax.is_empty()).then_some(Value::Object(syntax))
}

/// `parseThemeFile`.
pub fn parse_file(value: &Value) -> Result<Value, String> {
    if !value.is_object() {
        return Err(t("Theme files must contain a JSON object.").into());
    }
    if value["version"].as_f64() != Some(1.) {
        return Err(tr!(
            "This theme file uses an unsupported version. Expected {version}.",
            version = 1
        ));
    }
    let label =
        label_from(&value["name"]).ok_or(t("Theme files need a name (48 characters or fewer)."))?;
    let base = parse_appearance(&value["appearance"]).ok_or(t(
        "Theme files need an appearance of \"light\" or \"dark\".",
    ))?;
    if !value["colors"].is_object() {
        return Err(t("Theme files need a colors object.").into());
    }
    let id = match value.get("id") {
        None => id_from_name(label),
        Some(id) => id
            .as_str()
            .filter(|id| {
                (1..=48).contains(&id.len())
                    && !id.starts_with('-')
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
            .ok_or(t(
                "Theme ids may only contain lowercase letters, numbers, and hyphens.",
            ))?
            .to_owned(),
    };
    if RESERVED.contains(&id.as_str()) {
        return Err(tr!("The theme id \"{id}\" is reserved.", id));
    }
    let colors = overrides(&value["colors"])?;
    let collection = match value.get("collection") {
        None => None,
        Some(collection) => Some(
            collection_from(collection).ok_or(t("Theme collections need a valid id and label."))?,
        ),
    };
    let css = match value.get("css") {
        None => "",
        Some(css) => css
            .as_str()
            .filter(|css| css.encode_utf16().count() <= 100_000)
            .ok_or_else(css_too_long)?,
    };
    let seed = |name: &str| match value.get(name) {
        None => Ok(None),
        Some(color) => color
            .as_str()
            .filter(|color| is_color(color))
            .map(Some)
            .ok_or_else(|| tr!("The theme's \"{name}\" must be a literal CSS color.", name)),
    };
    let fallback = if value.get("canvas").is_some() && value.get("accent").is_some() {
        match (seed("canvas")?, seed("accent")?) {
            (Some(canvas), Some(accent)) => vivid(base, canvas, accent),
            _ => default_colors(base),
        }
    } else {
        default_colors(base)
    };
    let mut variants = Map::new();
    if let Some(named) = value.get("variants") {
        let named = named
            .as_object()
            .ok_or(t("Theme variants must be an object."))?;
        for (key, colors) in named {
            let mode = parse_appearance(&Value::from(key.as_str()))
                .ok_or(t("Theme variants may only be named \"light\" or \"dark\"."))?;
            if mode == base {
                return Err(tr!(
                    "Theme variants must not repeat the base appearance \"{appearance}\".",
                    appearance = key
                ));
            }
            variants.insert(
                key.clone(),
                filled(default_colors(mode), overrides(colors)?),
            );
        }
    }
    let mut theme = json!({
        "id": id,
        "label": label,
        "appearance": mode_key(base),
        "colors": filled(fallback, colors),
    });
    if !variants.is_empty() {
        theme["variants"] = Value::Object(variants);
    }
    if let Some(syntax) = syntax_from(&value["syntax"]) {
        theme["syntax"] = syntax;
    }
    if let Some(collection) = collection {
        theme["collection"] = collection;
    }
    if value["managed"] == true {
        theme["managed"] = Value::Bool(true);
    }
    if !css.is_empty() {
        theme["css"] = Value::from(css);
    }
    Ok(theme)
}

/// `renameTheme`: a copy under `name` and the id it derives. The collection stays behind.
pub fn rename(theme: &Value, name: &str) -> Result<Value, String> {
    let mut file = json!({"version": 1, "name": name});
    for key in [
        "appearance",
        "colors",
        "variants",
        "managed",
        "css",
        "syntax",
    ] {
        if let Some(value) = theme.get(key) {
            file[key] = value.clone();
        }
    }
    parse_file(&file)
}

/// `getStoredCustomThemeCollection`.
pub fn collection(id: &str, cx: &mut App) -> Vec<Value> {
    let mut themes = custom(cx);
    themes.retain(|theme| theme["collection"]["id"] == id);
    themes
}

/// `replaceCustomThemeCollection`: swaps every theme of a collection for `themes`, unless the
/// collection is no longer the `expected` one.
pub fn replace_collection(
    id: &str,
    themes: &[Value],
    expected: &[Value],
    cx: &mut App,
) -> Result<(), String> {
    if collection(id, cx) != expected {
        return Err(t(
            "Your installed themes changed while this package was downloading. Try again.",
        )
        .into());
    }
    let saved = custom(cx);
    let owned = |theme: &Value| theme["collection"]["id"] == id;
    let taken = |theme: &Value| {
        RESERVED.contains(&theme["id"].as_str().unwrap_or_default())
            || saved
                .iter()
                .any(|other| !owned(other) && other["id"] == theme["id"])
    };
    if let Some(theme) = themes.iter().find(|theme| taken(theme)) {
        return Err(tr!(
            "A theme named \"{label}\" is already installed.",
            label = theme["label"].as_str().unwrap_or_default()
        ));
    }
    let at = saved.iter().position(owned).unwrap_or(saved.len());
    let mut next: Vec<Value> = saved[..at].to_vec();
    next.extend_from_slice(themes);
    next.extend(saved[at..].iter().filter(|theme| !owned(theme)).cloned());
    save_all(next, cx);
    Ok(())
}

/// `serializeThemeFile`.
pub fn file(theme: &Value) -> String {
    let mut file = Map::new();
    file.insert("version".into(), json!(1));
    for (key, from) in [
        ("id", "id"),
        ("name", "label"),
        ("appearance", "appearance"),
        ("colors", "colors"),
        ("variants", "variants"),
        ("collection", "collection"),
        ("managed", "managed"),
        ("css", "css"),
        ("syntax", "syntax"),
    ] {
        if let Some(value) = theme.get(from) {
            file.insert(key.into(), value.clone());
        }
    }
    let text = serde_json::to_string_pretty(&Value::Object(file)).unwrap_or_default();
    format!("{text}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `culori` answers for each notation.
    #[test]
    fn every_css_notation_a_theme_can_use_is_read() {
        for (css, l, c, h, alpha) in [
            ("hsla(210, 50%, 40%, .5)", 0.49931, 0.09866, 250.433, 0.5),
            ("hsl(200grad 50% 40%)", 0.62581, 0.09150, 195.069, 1.),
            ("hwb(120 20% 30%)", 0.67168, 0.19869, 142.963, 1.),
            ("oklab(60% 25% -10%)", 0.6, 0.10770, 338.199, 1.),
            ("lab(50% 40 -30 / 50%)", 0.58730, 0.14261, 324.489, 0.5),
            ("lch(50% 30% 1turn)", 0.58397, 0.13771, 359.365, 1.),
            (
                "color(display-p3 0.2 0.5 0.9)",
                0.60404,
                0.18894,
                252.011,
                1.,
            ),
            ("color(srgb-linear .2 .5 .9)", 0.77212, 0.10392, 246.049, 1.),
            ("color(rec2020 .2 .5 .9)", 0.61396, 0.21539, 235.217, 1.),
            ("color(xyz .2 .3 .4)", 0.65554, 0.11765, 192.830, 1.),
            ("RebeccaPurple", 0.44027, 0.16030, 303.373, 1.),
        ] {
            let (color, opacity) = parse(css).expect(css);
            assert!((color.l - l).abs() < 0.0002, "{css}: {color:?}");
            assert!((color.c - c).abs() < 0.0002, "{css}: {color:?}");
            assert!(
                (color.h.rem_euclid(360.) - h).abs() < 0.1,
                "{css}: {color:?}"
            );
            assert!((opacity - alpha).abs() < 1e-9, "{css}");
        }
        assert_eq!(parse("transparent").map(|(_, alpha)| alpha), Some(0.));
        for refused in ["re", "color(foo 1 1 1)", "rgb(1 2)", "var(--x)"] {
            assert!(parse(refused).is_none(), "{refused}");
        }
    }

    fn golden() -> Value {
        serde_json::from_str(include_str!("theme_palette_golden.json")).expect("golden")
    }

    fn mode(value: &Value) -> Appearance {
        if value == "dark" {
            Appearance::Dark
        } else {
            Appearance::Light
        }
    }

    /// Each channel within one step: the web rounds through the same maths.
    fn assert_close(ours: &Colors, web: &Value, what: &str) {
        for (role, expected) in web.as_object().expect("hex map") {
            let expected = expected.as_str().expect("hex");
            let got = to_hex(color(ours, role)).unwrap_or_default();
            let channels = |hex: &str| {
                (1..hex.len())
                    .step_by(2)
                    .map(|at| i32::from_str_radix(&hex[at..at + 2], 16).expect("hex"))
                    .collect::<Vec<_>>()
            };
            let near = got.len() == expected.len()
                && channels(&got)
                    .iter()
                    .zip(channels(expected))
                    .all(|(a, b)| (a - b).abs() <= 1);
            assert!(near, "{what} {role}: {got} is not the web's {expected}");
        }
    }

    #[test]
    fn palettes_match_the_webs() {
        let golden = golden();
        for case in golden["vivid"].as_array().expect("vivid") {
            let text = |key: &str| case[key].as_str().expect("text");
            let ours = vivid(mode(&case["appearance"]), text("canvas"), text("accent"));
            assert_close(&ours, &case["hex"], text("canvas"));
        }
        let base = standard(Appearance::Dark);
        for case in golden["family"].as_array().expect("family") {
            let role = case["role"].as_str().expect("role");
            let ours = update_family(Appearance::Dark, &base, role, "#7c3aed");
            assert_close(&ours, &case["hex"], role);
        }
    }

    #[test]
    fn colours_and_ids_are_written_as_the_web_writes_them() {
        for (from, to) in [
            ("#fff", "oklch(1 0 0)"),
            ("#7c3aed80", "oklch(0.541337 0.246586 293.009 / 0.502)"),
            ("oklch(0.62 0.2 280)", "oklch(0.62 0.2 280)"),
            ("rgb(10 20 30)", "oklch(0.186989 0.025336 249.323)"),
        ] {
            assert_eq!(canonical(from).as_deref(), Some(to));
        }
        assert_eq!(canonical("#12"), None);
        for (name, id) in [
            ("My Theme 2!", "my-theme-2"),
            ("żółw", "w"),
            ("日本", "theme-qmsg4k"),
        ] {
            assert_eq!(id_from_name(name), id);
        }
    }
}
