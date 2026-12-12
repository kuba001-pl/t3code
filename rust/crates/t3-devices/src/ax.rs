use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// An accessibility snapshot: the elements on screen as a tree.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The app in front, when the backend knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub nodes: Vec<AxNode>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AxNode {
    /// `@e3`. Taps and types take it until the screen changes.
    #[serde(rename = "ref")]
    pub reference: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Accessibility identifier or Android resource id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<Rect>,
    /// States such as `clickable`, `checked`, `focused`, `disabled`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<AxNode>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
}

impl Snapshot {
    pub fn find(&self, reference: &str) -> Option<&AxNode> {
        fn walk<'a>(nodes: &'a [AxNode], reference: &str) -> Option<&'a AxNode> {
            nodes.iter().find_map(|n| {
                (n.reference == reference)
                    .then_some(n)
                    .or_else(|| walk(&n.children, reference))
            })
        }
        walk(&self.nodes, reference)
    }

    /// One line per element, indented by depth:
    /// `@e3 [button] "Wi-Fi" id=wifi [checked] (540,612)`.
    pub fn to_text(&self) -> String {
        // Debug-quoting would escape non-ASCII such as iOS's narrow no-break space.
        fn quote(s: &str) -> String {
            format!("\"{}\"", s.replace('"', "\\\"").replace('\n', "\\n"))
        }
        fn walk(out: &mut String, nodes: &[AxNode], depth: usize) {
            for n in nodes {
                let _ = write!(
                    out,
                    "{:indent$}{} [{}]",
                    "",
                    n.reference,
                    n.role,
                    indent = depth * 2
                );
                if let Some(label) = &n.label {
                    let _ = write!(out, " {}", quote(label));
                }
                if let Some(value) = &n.value {
                    let _ = write!(out, " value={}", quote(value));
                }
                if let Some(id) = &n.id {
                    let _ = write!(out, " id={id}");
                }
                if !n.flags.is_empty() {
                    let _ = write!(out, " [{}]", n.flags.join(" "));
                }
                if let Some(frame) = &n.frame {
                    let (x, y) = frame.center();
                    let _ = write!(out, " ({},{})", x.round(), y.round());
                }
                out.push('\n');
                walk(out, &n.children, depth + 1);
            }
        }
        let mut out = String::new();
        if let Some(app) = &self.app {
            let _ = writeln!(out, "App: {app}");
        }
        walk(&mut out, &self.nodes, 0);
        out
    }
}

pub(crate) fn non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_finds_nested_refs() {
        let snapshot = Snapshot {
            app: Some("com.example".into()),
            nodes: vec![AxNode {
                reference: "@e1".into(),
                role: "list".into(),
                children: vec![AxNode {
                    reference: "@e2".into(),
                    role: "button".into(),
                    label: Some("Wi-Fi".into()),
                    flags: vec!["clickable".into()],
                    frame: Some(Rect {
                        x: 0.0,
                        y: 100.0,
                        width: 100.0,
                        height: 50.0,
                    }),
                    ..AxNode::default()
                }],
                ..AxNode::default()
            }],
        };
        assert_eq!(
            snapshot.to_text(),
            "App: com.example\n@e1 [list]\n  @e2 [button] \"Wi-Fi\" [clickable] (50,125)\n"
        );
        assert_eq!(snapshot.find("@e2").unwrap().role, "button");
        assert!(snapshot.find("@e9").is_none());
    }
}
