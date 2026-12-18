//! Style-driven visibility: ODF text and paragraph styles that set `text:display`, and Word
//! character and paragraph styles whose `w:vanish` toggles along their `basedOn` chains.

use std::collections::HashMap;

use super::text::{all, children, word_style_child, word_vanish};
use super::tree::Tree;

#[derive(Clone, Debug, Default)]
pub struct OdfTextStyle {
    pub parent: Option<String>,
    pub hidden: Option<bool>,
    /// `resolved`: `Some(value)` once resolved (the value itself may be undefined).
    pub resolved: Option<Option<bool>>,
}

/// ODF 1.3 Part 3 §19.510: parent-style-name names a common style, never an automatic one.
#[derive(Clone, Debug, Default)]
pub struct OdfStyleFamily {
    pub common: HashMap<String, OdfTextStyle>,
    pub automatic: HashMap<String, OdfTextStyle>,
}

#[derive(Clone, Debug, Default)]
pub struct OdfTextStyles {
    pub text: OdfStyleFamily,
    pub paragraph: OdfStyleFamily,
}

pub fn odf_text_style_hidden(styles: &mut OdfStyleFamily, name: &str) -> Option<bool> {
    let Some(automatic) = styles.automatic.get(name) else {
        return odf_common_text_style_hidden(&mut styles.common, name);
    };
    if automatic.hidden.is_some() {
        return automatic.hidden;
    }
    match automatic.parent.clone() {
        None => None,
        Some(parent) => odf_common_text_style_hidden(&mut styles.common, &parent),
    }
}

fn odf_common_text_style_hidden(
    styles: &mut HashMap<String, OdfTextStyle>,
    name: &str,
) -> Option<bool> {
    let style = styles.get(name)?;
    if let Some(resolved) = style.resolved {
        return resolved;
    }
    let mut visited: Vec<String> = Vec::new();
    let mut hidden = None;
    let mut current = Some(name.to_owned());
    while let Some(key) = current {
        let Some(style) = styles.get(&key) else {
            break;
        };
        if visited.contains(&key) {
            break;
        }
        if let Some(resolved) = style.resolved {
            hidden = resolved;
            break;
        }
        visited.push(key.clone());
        hidden = style.hidden;
        if hidden.is_some() {
            break;
        }
        current = style.parent.clone();
    }
    for key in visited {
        if let Some(style) = styles.get_mut(&key) {
            style.resolved = Some(hidden);
        }
    }
    hidden
}

#[derive(Clone, Debug)]
struct WordStyleToggle {
    vanish: Option<bool>,
    based_on: Option<String>,
    /// `toggled`: `Some(value)` once computed.
    toggled: Option<Option<bool>>,
}

/// `wordStyleToggled`: each true vanish along a basedOn chain toggles the inherited state; a
/// false value or a cycle leaves it uncertain.
fn word_style_toggled(styles: &mut HashMap<String, WordStyleToggle>, id: &str) -> Option<bool> {
    let mut chain: Vec<String> = Vec::new();
    let mut toggled = Some(false);
    let mut current = Some(id.to_owned());
    while let Some(key) = current {
        let Some(style) = styles.get(&key) else {
            break;
        };
        if let Some(value) = style.toggled {
            toggled = value;
            break;
        }
        if chain.contains(&key) || style.vanish == Some(false) {
            toggled = None;
            if !chain.contains(&key) {
                chain.push(key.clone());
            }
            break;
        }
        chain.push(key.clone());
        current = style.based_on.clone();
    }
    for key in chain.iter().rev() {
        let style = styles.get_mut(key).expect("chained style");
        if toggled.is_some() && style.vanish == Some(true) {
            toggled = toggled.map(|t| !t);
        }
        style.toggled = Some(toggled);
    }
    toggled
}

/// `wordStyleVisibility`'s returned function: whether a run's style combination hides it.
pub struct WordStyleVisibility {
    character: HashMap<String, WordStyleToggle>,
    paragraph: HashMap<String, WordStyleToggle>,
    default_paragraph: Option<String>,
    table_can_toggle: bool,
    paragraph_can_toggle: bool,
    paragraph_styles: HashMap<usize, Option<String>>,
}

fn style_attr(tree: &Tree, id: Option<usize>, key: &str) -> Option<String> {
    id.and_then(|id| {
        tree.nodes[id]
            .word_style_attrs
            .as_ref()
            .and_then(|attrs| attrs.get(key).map(str::to_owned))
    })
}

impl WordStyleVisibility {
    /// `wordStyleVisibility(styles)`: `None` when no style can hide a run.
    pub fn new(tree: &Tree) -> Option<Self> {
        let root = Some(0);
        let definitions = word_style_child(tree, root, "styles");
        let run_defaults = word_style_child(
            tree,
            word_style_child(tree, definitions, "docDefaults"),
            "rPrDefault",
        );
        let default_vanish =
            word_style_child(tree, word_style_child(tree, run_defaults, "rPr"), "vanish");
        if word_vanish(default_vanish.and_then(|id| tree.nodes[id].word_style_attrs.as_ref()))
            == Some(true)
        {
            return None;
        }
        let mut character = HashMap::new();
        let mut paragraph = HashMap::new();
        let mut default_paragraph = None;
        let mut table_can_toggle = false;
        for style in definitions.map(|d| children(tree, d)).unwrap_or_default() {
            let node = &tree.nodes[style];
            let Some(attrs) = node.word_style_attrs.as_ref() else {
                continue;
            };
            let Some(style_id) = attrs.get("styleId").filter(|id| !id.is_empty()) else {
                continue;
            };
            if node.name != "style" {
                continue;
            }
            let kind = attrs.get("type");
            if kind == Some("table") {
                table_can_toggle = table_can_toggle
                    || all(tree, style, &["vanish"], &["rPrChange"])
                        .into_iter()
                        .any(|v| {
                            word_vanish(tree.nodes[v].word_style_attrs.as_ref()) == Some(true)
                        });
                continue;
            }
            let vanish =
                word_style_child(tree, word_style_child(tree, Some(style), "rPr"), "vanish");
            let defined = WordStyleToggle {
                vanish: word_vanish(vanish.and_then(|id| tree.nodes[id].word_style_attrs.as_ref())),
                based_on: style_attr(tree, word_style_child(tree, Some(style), "basedOn"), "val"),
                toggled: None,
            };
            if kind == Some("character") {
                character.insert(style_id.to_owned(), defined);
            } else if kind.unwrap_or("paragraph") == "paragraph" {
                paragraph.insert(style_id.to_owned(), defined);
                if matches!(
                    attrs.get("default").map(super::text::js_trim),
                    Some("true" | "1" | "on")
                ) {
                    default_paragraph = Some(style_id.to_owned());
                }
            }
        }
        let paragraph_can_toggle = paragraph.values().any(|s| s.vanish == Some(true));
        if !paragraph_can_toggle && !character.values().any(|s| s.vanish == Some(true)) {
            return None;
        }
        Some(Self {
            character,
            paragraph,
            default_paragraph,
            table_can_toggle,
            paragraph_can_toggle,
            paragraph_styles: HashMap::new(),
        })
    }

    pub fn hidden(&mut self, tree: &Tree, id: Option<&str>, ancestors: &[usize]) -> bool {
        let character_toggles = match id {
            None => Some(false),
            Some(id) => word_style_toggled(&mut self.character, id),
        };
        let Some(character_toggles) = character_toggles else {
            return false;
        };
        if !character_toggles && !self.paragraph_can_toggle {
            return false;
        }
        if self.table_can_toggle && ancestors.iter().any(|a| tree.nodes[*a].name == "tbl") {
            return false;
        }
        let owner = ancestors
            .iter()
            .rev()
            .find(|a| tree.nodes[**a].name == "p" && tree.nodes[**a].word_style_attrs.is_some())
            .copied();
        let paragraph_id = match owner.and_then(|o| self.paragraph_styles.get(&o).cloned()) {
            Some(known) => known,
            None => {
                let named = style_attr(
                    tree,
                    word_style_child(tree, word_style_child(tree, owner, "pPr"), "pStyle"),
                    "val",
                );
                let chosen = match named {
                    Some(named) if !named.is_empty() && self.paragraph.contains_key(&named) => {
                        Some(named)
                    }
                    _ => self.default_paragraph.clone(),
                };
                if let Some(owner) = owner {
                    self.paragraph_styles.insert(owner, chosen.clone());
                }
                chosen
            }
        };
        let paragraph_toggles = match paragraph_id {
            None => Some(false),
            Some(id) => word_style_toggled(&mut self.paragraph, &id),
        };
        paragraph_toggles.is_some_and(|toggles| toggles != character_toggles)
    }
}
