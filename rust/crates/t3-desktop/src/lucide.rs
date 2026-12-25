//! Every Lucide icon, for the one a project is marked with (`lucideIconByName.ts`). The app's own
//! icons are files under `assets/icons`; these are one table, read when an icon is first asked for.

use std::collections::HashMap;
use std::sync::OnceLock;

/// `Name Alias …|<svg children>` a line, by name (Lucide 0.564, ISC).
const TABLE: &str = include_str!("../assets/lucide.txt");
/// Where [`crate::assets::Assets`] serves them from.
pub const PREFIX: &str = "lucide/";

struct Icons {
    names: Vec<String>,
    bodies: HashMap<&'static str, &'static str>,
}

fn icons() -> &'static Icons {
    static ICONS: OnceLock<Icons> = OnceLock::new();
    ICONS.get_or_init(|| {
        let mut icons = Icons {
            names: Vec::new(),
            bodies: HashMap::new(),
        };
        for (names, body) in TABLE.lines().filter_map(|line| line.split_once('|')) {
            for (index, name) in names.split(' ').enumerate() {
                if index == 0 {
                    icons.names.push(kebab(name));
                }
                icons.bodies.insert(name, body);
            }
        }
        icons
    })
}

/// `toKebabName`: `ArrowDown01` is `arrow-down-01`.
fn kebab(pascal: &str) -> String {
    let mut name = String::with_capacity(pascal.len() + 4);
    let mut digits = false;
    for c in pascal.chars() {
        let starts = c.is_ascii_uppercase() || (c.is_ascii_digit() && !digits);
        if starts && !name.is_empty() {
            name.push('-');
        }
        digits = c.is_ascii_digit() || (digits && c.is_ascii_lowercase());
        name.push(c.to_ascii_lowercase());
    }
    name
}

/// `toPascalName`.
fn pascal(kebab: &str) -> String {
    kebab
        .split('-')
        .flat_map(|part| {
            let mut chars = part.chars();
            let first = chars.next().map(|c| c.to_ascii_uppercase());
            first.into_iter().chain(chars)
        })
        .collect()
}

pub fn exists(name: &str) -> bool {
    icons().bodies.contains_key(pascal(name).as_str())
}

/// The names holding `part`, in Lucide's order.
pub fn matching(part: &str) -> impl Iterator<Item = &'static str> {
    let names = icons().names.iter().map(String::as_str);
    names.filter(move |name| name.contains(part))
}

pub fn svg(name: &str) -> Option<Vec<u8>> {
    let body = icons().bodies.get(pascal(name).as_str())?;
    // `svg.lucide[stroke-width="2"]` is drawn at 1.75.
    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.75\" stroke-linecap=\"round\" stroke-linejoin=\"round\">{body}</svg>"
    );
    Some(svg.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_names_find_their_icon() {
        // Old names and both spellings of digits.
        for name in [
            "code-2",
            "code-xml",
            "globe-2",
            "layers-3",
            "arrow-down-0-1",
            "arrow-down-01",
        ] {
            assert!(exists(name), "{name}");
        }
        assert!(!exists("no-such-icon"));
        for name in matching("") {
            assert!(exists(name), "{name}");
        }
    }
}
