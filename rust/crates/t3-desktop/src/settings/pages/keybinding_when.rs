//! `WhenClauseControl` and `WhenExpressionBuilder`: the when-clause trigger on a keybinding row
//! and its popover, which edits the clause as text or as nested conditions and groups. Edits land
//! in the row's draft (`kb-draft:{row}`), which the row saves with its key.

use std::sync::LazyLock;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, anchored, deferred, div, px,
};
use serde_json::{Value, json};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::{Theme, radius};
use crate::ui::Tipped as _;
use crate::ui::icon;

const CORE_VARIABLES: [&str; 8] = [
    "terminalFocus",
    "terminalOpen",
    "previewOpen",
    "composerEmpty",
    "isWeb",
    "isDesktop",
    "true",
    "false",
];

const DEFAULT_VARIABLE: &str = "terminalFocus";
const PARSE_ERROR: &str = "Use variables with !, &&, ||, and parentheses.";

/// `buildWhenVariableOptions`: the core variables first, then those the defaults use.
static VARIABLES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut known: Vec<String> = CORE_VARIABLES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    for when in super::keybindings::default_whens() {
        if let Some(ast) = parse(when) {
            for name in identifiers(&ast) {
                if !known.contains(&name) {
                    known.push(name);
                }
            }
        }
    }
    let (core, mut rest): (Vec<String>, Vec<String>) = known
        .into_iter()
        .partition(|name| CORE_VARIABLES.contains(&name.as_str()));
    rest.sort_by_key(|name| name.to_lowercase());
    core.into_iter().chain(rest).collect()
});

fn is_known(name: &str) -> bool {
    VARIABLES.iter().any(|known| known == name)
}

/// `parseKeybindingWhenExpression`, as the AST the server sends (`whenAst`).
pub fn parse(expression: &str) -> Option<Value> {
    #[derive(Clone, PartialEq)]
    enum Token {
        Ident(String),
        Not,
        And,
        Or,
        Open,
        Close,
    }
    let chars: Vec<char> = expression.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if current.is_whitespace() {
            index += 1;
            continue;
        }
        match (current, chars.get(index + 1)) {
            ('&', Some('&')) => {
                tokens.push(Token::And);
                index += 2;
                continue;
            }
            ('|', Some('|')) => {
                tokens.push(Token::Or);
                index += 2;
                continue;
            }
            _ => {}
        }
        match current {
            '!' => tokens.push(Token::Not),
            '(' => tokens.push(Token::Open),
            ')' => tokens.push(Token::Close),
            c if c.is_ascii_alphabetic() || c == '_' => {
                let mut end = index + 1;
                while end < chars.len()
                    && (chars[end].is_ascii_alphanumeric() || matches!(chars[end], '_' | '.' | '-'))
                {
                    end += 1;
                }
                tokens.push(Token::Ident(chars[index..end].iter().collect()));
                index = end;
                continue;
            }
            _ => return None,
        }
        index += 1;
    }
    if tokens.is_empty() {
        return None;
    }
    struct Parser {
        tokens: Vec<Token>,
        index: usize,
    }
    impl Parser {
        fn primary(&mut self, depth: usize) -> Option<Value> {
            if depth > 64 {
                return None;
            }
            match self.tokens.get(self.index)?.clone() {
                Token::Ident(name) => {
                    self.index += 1;
                    Some(json!({ "type": "identifier", "name": name }))
                }
                Token::Open => {
                    self.index += 1;
                    let inner = self.or(depth + 1)?;
                    if self.tokens.get(self.index) != Some(&Token::Close) {
                        return None;
                    }
                    self.index += 1;
                    Some(inner)
                }
                _ => None,
            }
        }
        fn unary(&mut self, depth: usize) -> Option<Value> {
            let mut count = 0;
            while self.tokens.get(self.index) == Some(&Token::Not) {
                self.index += 1;
                count += 1;
                if count > 64 {
                    return None;
                }
            }
            let mut node = self.primary(depth)?;
            for _ in 0..count {
                node = json!({ "type": "not", "node": node });
            }
            Some(node)
        }
        fn and(&mut self, depth: usize) -> Option<Value> {
            let mut left = self.unary(depth)?;
            while self.tokens.get(self.index) == Some(&Token::And) {
                self.index += 1;
                let right = self.unary(depth)?;
                left = json!({ "type": "and", "left": left, "right": right });
            }
            Some(left)
        }
        fn or(&mut self, depth: usize) -> Option<Value> {
            let mut left = self.and(depth)?;
            while self.tokens.get(self.index) == Some(&Token::Or) {
                self.index += 1;
                let right = self.and(depth)?;
                left = json!({ "type": "or", "left": left, "right": right });
            }
            Some(left)
        }
    }
    let mut parser = Parser { tokens, index: 0 };
    let ast = parser.or(0)?;
    (parser.index == parser.tokens.len()).then_some(ast)
}

/// `whenAstToExpression`.
pub fn expression(node: &Value) -> String {
    let wrap = |node: &Value| match node["type"].as_str() {
        Some("identifier" | "not") => expression(node),
        _ => format!("({})", expression(node)),
    };
    match node["type"].as_str() {
        Some("identifier") => node["name"].as_str().unwrap_or_default().to_owned(),
        Some("not") => format!("!{}", wrap(&node["node"])),
        Some("and") => format!("{} && {}", wrap(&node["left"]), wrap(&node["right"])),
        Some("or") => format!("{} || {}", wrap(&node["left"]), wrap(&node["right"])),
        _ => String::new(),
    }
}

fn identifiers(node: &Value) -> Vec<String> {
    let mut names = Vec::new();
    fn walk(node: &Value, names: &mut Vec<String>) {
        match node["type"].as_str() {
            Some("identifier") => {
                let name = node["name"].as_str().unwrap_or_default().to_owned();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            Some("not") => walk(&node["node"], names),
            Some("and" | "or") => {
                walk(&node["left"], names);
                walk(&node["right"], names);
            }
            _ => {}
        }
    }
    walk(node, &mut names);
    names
}

/// `unknownWhenVariables`.
fn unknown(node: &Value) -> Vec<String> {
    let mut names: Vec<String> = identifiers(node)
        .into_iter()
        .filter(|name| !is_known(name))
        .collect();
    names.sort();
    names
}

fn ident(name: &str) -> Value {
    json!({ "type": "identifier", "name": name })
}

fn negate(node: Value) -> Value {
    json!({ "type": "not", "node": node })
}

fn flatten(node: &Value, operator: &str) -> Vec<Value> {
    if node["type"].as_str() != Some(operator) {
        return vec![node.clone()];
    }
    let mut children = flatten(&node["left"], operator);
    children.extend(flatten(&node["right"], operator));
    children
}

fn group(children: Vec<Value>, operator: &str) -> Option<Value> {
    let mut children = children.into_iter();
    let first = children.next()?;
    Some(children.fold(
        first,
        |left, right| json!({ "type": operator, "left": left, "right": right }),
    ))
}

/// `conditionParts`.
fn condition(node: &Value) -> Option<(String, bool)> {
    match node["type"].as_str() {
        Some("identifier") => Some((node["name"].as_str()?.to_owned(), false)),
        Some("not") if node["node"]["type"] == "identifier" => {
            Some((node["node"]["name"].as_str()?.to_owned(), true))
        }
        _ => None,
    }
}

fn default_group(operator: &str) -> Value {
    json!({
        "type": operator,
        "left": ident(DEFAULT_VARIABLE),
        "right": negate(ident(DEFAULT_VARIABLE)),
    })
}

#[derive(Clone)]
enum Edit {
    Negate(bool),
    Ident(String),
    Operator(&'static str),
    AddCondition,
    AddGroup,
    RemoveChild(usize),
    Unwrap,
}

fn operator_of(node: &Value) -> &'static str {
    if node["type"] == "or" { "or" } else { "and" }
}

fn apply_here(node: &Value, edit: &Edit) -> Value {
    match edit {
        Edit::Negate(negated) => match condition(node) {
            Some((name, _)) => {
                if *negated {
                    negate(ident(&name))
                } else {
                    ident(&name)
                }
            }
            None if *negated => negate(node.clone()),
            None => node.clone(),
        },
        Edit::Ident(name) => match condition(node) {
            Some((_, true)) => negate(ident(name)),
            Some((_, false)) => ident(name),
            None => node.clone(),
        },
        Edit::Operator(next) => {
            let operator = operator_of(node);
            if operator == *next {
                return node.clone();
            }
            group(flatten(node, operator), next).unwrap_or_else(|| node.clone())
        }
        Edit::AddCondition => {
            let operator = operator_of(node);
            let mut children = flatten(node, operator);
            children.push(ident(DEFAULT_VARIABLE));
            group(children, operator).unwrap_or_else(|| node.clone())
        }
        Edit::AddGroup => {
            let operator = operator_of(node);
            let nested = if operator == "and" { "or" } else { "and" };
            let mut children = flatten(node, operator);
            children.push(default_group(nested));
            group(children, operator).unwrap_or_else(|| node.clone())
        }
        Edit::RemoveChild(index) => {
            let operator = operator_of(node);
            let mut children = flatten(node, operator);
            if *index < children.len() {
                children.remove(*index);
            }
            group(children, operator).unwrap_or_else(|| ident(DEFAULT_VARIABLE))
        }
        Edit::Unwrap => node["node"].clone(),
    }
}

/// Applies an edit to the node at `path` (child indexes into flattened groups).
fn apply(node: &Value, path: &[usize], edit: &Edit) -> Value {
    let Some((&first, rest)) = path.split_first() else {
        return apply_here(node, edit);
    };
    match node["type"].as_str() {
        Some(operator @ ("and" | "or")) => {
            let mut children = flatten(node, operator);
            if let Some(child) = children.get_mut(first) {
                *child = apply(child, rest, edit);
            }
            group(children, operator).unwrap_or_else(|| node.clone())
        }
        Some("not") => negate(apply(&node["node"], rest, edit)),
        _ => node.clone(),
    }
}

fn draft_key(eid: &str) -> String {
    format!("kb-draft:{eid}")
}

fn text_key(eid: &str) -> String {
    format!("kb-when-text:{eid}")
}

fn input_id(eid: &str) -> String {
    format!("kb-when-expr:{eid}")
}

pub fn menu_id(eid: &str) -> SharedString {
    SharedString::from(format!("kb-when:{eid}"))
}

fn current(view: &SettingsView, eid: &str) -> Option<Value> {
    view.scratch
        .get(&draft_key(eid))
        .map(|draft| draft["when"].clone())
        .filter(|when| !when.is_null())
}

/// Sets the draft clause from the visual editor; the text field then shows its expression.
fn commit(view: &mut SettingsView, eid: &str, next: Option<Value>, cx: &mut Context<SettingsView>) {
    if let Some(draft) = view.scratch.get_mut(&draft_key(eid)) {
        draft["when"] = next.unwrap_or(Value::Null);
        draft["valid"] = Value::Bool(true);
    }
    view.scratch.remove(&text_key(eid));
    view.inputs.remove(&input_id(eid));
    cx.notify();
}

fn edit(
    view: &mut SettingsView,
    eid: &str,
    path: &[usize],
    change: &Edit,
    cx: &mut Context<SettingsView>,
) {
    let Some(root) = current(view, eid) else {
        return;
    };
    let next = apply(&root, path, change);
    commit(view, eid, Some(next), cx);
}

/// Closes the popover (or only its open select) and keeps the last valid clause.
pub fn close(view: &mut SettingsView, eid: &str, cx: &mut Context<SettingsView>) {
    if view.scratch.remove("kb-submenu").is_some() {
        cx.notify();
        return;
    }
    view.open_menu = None;
    if let Some(draft) = view.scratch.get_mut(&draft_key(eid)) {
        draft["valid"] = Value::Bool(true);
    }
    view.scratch.remove(&text_key(eid));
    view.inputs.remove(&input_id(eid));
    cx.notify();
}

/// `Button variant="outline" size="compact"` with a plus.
fn compact_button(
    id: SharedString,
    label: &str,
    primary: bool,
    disabled: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let base = if primary {
        super::wizard::primary_button(id, label.to_owned(), disabled, theme)
    } else {
        widgets::outline_button(id, None, label.to_owned(), false, theme)
            .when(disabled, |button| button.opacity(0.64))
    };
    let color = if primary {
        theme.primary_foreground
    } else {
        theme.foreground
    };
    base.h(dp(28.))
        .px(dp(7.))
        .gap(dp(6.))
        .flex_row_reverse()
        .child(icon("plus", dp(14.), color))
}

fn remove_button(
    id: SharedString,
    label: &'static str,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    widgets::ghost_button(id, None, None, 28., theme)
        .child(icon("minus", dp(14.), theme.muted_foreground))
        .tip(label)
}

fn not_toggle(id: SharedString, pressed: bool, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(dp(28.))
        .min_w(dp(40.))
        .px(dp(7.))
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .map(|toggle| {
            if pressed {
                toggle
                    .bg(widgets::fade(theme.input, 0.64))
                    .text_color(theme.foreground)
            } else {
                toggle
                    .bg(widgets::field_bg(theme))
                    .text_color(theme.muted_foreground)
                    .hover(move |style| style.bg(hover))
            }
        })
        .child(t("Not"))
}

/// `SelectTrigger size="compact"` and its list, which opens inside the popover.
#[allow(clippy::too_many_arguments)]
fn select(
    view: &SettingsView,
    id: String,
    value: &str,
    options: Vec<(String, String)>,
    warning: Option<String>,
    width: Option<f32>,
    on_pick: impl Fn(&mut SettingsView, String, &mut Context<SettingsView>) + Clone + 'static,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let open = view.scratch.get("kb-submenu").and_then(Value::as_str) == Some(id.as_str());
    let label = options
        .iter()
        .find(|(option, _)| option == value)
        .map_or_else(|| value.to_owned(), |(_, label)| label.clone());
    let hover = if theme.is_dark() {
        widgets::fade(theme.input, 0.5)
    } else {
        widgets::fade(theme.accent, 0.5)
    };
    let toggle_id = id.clone();
    let trigger = div()
        .id(SharedString::from(format!("{id}-trigger")))
        .map(|trigger| widgets::tabbed(trigger, theme))
        .flex()
        .items_center()
        .gap_1()
        .h(dp(28.))
        .px(dp(7.))
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .bg(widgets::field_bg(theme))
        .shadow(widgets::shadow_xs(theme))
        .text_sm()
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .map(|trigger| match width {
            Some(width) => trigger.w(px(width)).flex_none(),
            None => trigger.flex_1().min_w_0(),
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            if this.scratch.get("kb-submenu").and_then(Value::as_str) == Some(toggle_id.as_str()) {
                this.scratch.remove("kb-submenu");
            } else {
                this.scratch
                    .insert("kb-submenu".into(), Value::from(toggle_id.clone()));
            }
            cx.notify();
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(label),
        )
        .children(warning.map(|warning| {
            div()
                .id(SharedString::from(format!("{id}-warning")))
                .flex()
                .items_center()
                .justify_center()
                .size(dp(18.))
                .child(icon("triangle-alert", dp(14.), theme.warning))
                .tip(warning)
        }))
        .child(icon(
            "chevron-down",
            dp(14.),
            widgets::fade(theme.muted_foreground, 0.8),
        ));
    let list = open.then(|| {
        deferred(
            // Kept inside the window, as the web's select positioner does.
            anchored().snap_to_window_with_margin(dp(8.)).child(
                div().pt(dp(32.)).child(
                    crate::menu::panel(theme)
                        .on_escape(cx.listener(|this, (): &(), _, cx| {
                            this.scratch.remove("kb-submenu");
                            cx.notify();
                        }))
                        .id(SharedString::from(format!("{id}-list")))
                        .flex()
                        .flex_col()
                        .min_w(dp(160.))
                        .max_h(dp(288.))
                        .overflow_y_scroll()
                        .p_1()
                        .children(options.into_iter().map(|(option, label)| {
                            let (on_pick, by_key) = (on_pick.clone(), on_pick.clone());
                            let picked = option.clone();
                            let selected = option == value;
                            widgets::menu_item(
                                SharedString::from(format!("{id}-option-{option}")),
                                None,
                                label,
                                selected,
                                true,
                                theme,
                            )
                            .flex_none()
                            // Mouse-down: the popover's outside-click closes only this list.
                            .on_mouse_down(
                                gpui_kit::MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.scratch.remove("kb-submenu");
                                    on_pick(this, option.clone(), cx);
                                }),
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.scratch.remove("kb-submenu");
                                    by_key(this, picked.clone(), cx);
                                },
                            ))
                        })),
                ),
            ),
        )
        .with_priority(2)
    });
    div()
        .relative()
        .map(|wrapper| match width {
            Some(_) => wrapper.flex_none(),
            None => wrapper.flex_1().min_w_0().flex(),
        })
        .child(trigger)
        .children(list)
        .into_any_element()
}

/// `WhenExpressionNodeEditor`.
#[allow(clippy::too_many_arguments)]
fn node_editor(
    view: &SettingsView,
    eid: &str,
    node: &Value,
    path: Vec<usize>,
    removal: Option<(Vec<usize>, Option<usize>)>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let depth = path.len();
    let key = path
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join("-");
    let element_id = |part: &str| SharedString::from(format!("kb-when-{eid}-{key}-{part}"));
    let remove = removal.map(|(parent, index)| {
        let label = if depth == 0 {
            t("Clear all conditions")
        } else if condition(node).is_some() {
            t("Remove condition")
        } else {
            t("Remove group and its conditions")
        };
        let eid = eid.to_owned();
        remove_button(element_id("remove"), label, theme).on_click(cx.listener(
            move |this, _, _, cx| match index {
                Some(index) => edit(this, &eid, &parent, &Edit::RemoveChild(index), cx),
                None => commit(this, &eid, None, cx),
            },
        ))
    });
    let connector = |child: AnyElement, strong: bool| {
        let line = if strong {
            theme.border
        } else {
            widgets::fade(theme.border, 0.7)
        };
        div()
            .relative()
            .pl_4()
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(dp(6.))
                    .w(px(1.))
                    .bg(line),
            )
            .child(
                div()
                    .absolute()
                    .top(dp(16.))
                    .left(dp(6.))
                    .h(px(1.))
                    .w(dp(10.))
                    .bg(line),
            )
            .child(child)
            .into_any_element()
    };

    if let Some((name, negated)) = condition(node) {
        let warning = (!is_known(&name)).then(|| {
            t("T3 Code does not recognize this condition yet. It can still be saved, but it may not match unless the runtime provides it.").to_owned()
        });
        let mut options: Vec<(String, String)> = VARIABLES
            .iter()
            .map(|name| (name.clone(), name.clone()))
            .collect();
        if !is_known(&name) {
            options.insert(0, (name.clone(), name.clone()));
        }
        let negate_eid = eid.to_owned();
        let negate_path = path.clone();
        let pick_eid = eid.to_owned();
        let pick_path = path.clone();
        let variable = select(
            view,
            format!("kb-var-{eid}-{key}"),
            &name,
            options,
            warning,
            None,
            move |this, value, cx| edit(this, &pick_eid, &pick_path, &Edit::Ident(value), cx),
            theme,
            cx,
        );
        return div()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_2()
            .rounded(radius())
            .border_1()
            .border_color(widgets::fade(theme.border, 0.7))
            .bg(widgets::fade(theme.background, 0.6))
            .child(
                not_toggle(element_id("not"), negated, theme).on_click(cx.listener(
                    move |this, _, _, cx| {
                        edit(this, &negate_eid, &negate_path, &Edit::Negate(!negated), cx);
                    },
                )),
            )
            .child(variable)
            .children(remove)
            .into_any_element();
    }

    let nested = depth > 0;
    if node["type"] == "not" {
        let unwrap_eid = eid.to_owned();
        let unwrap_path = path.clone();
        let mut child_path = path.clone();
        child_path.push(0);
        let child = node_editor(view, eid, &node["node"], child_path, None, theme, cx);
        return div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded(dp(8.))
            .border_1()
            .map(|box_| {
                if nested {
                    box_.border_color(widgets::fade(theme.border, 0.5))
                        .bg(widgets::fade(theme.background, 0.5))
                } else {
                    box_.border_color(widgets::fade(theme.border, 0.7))
                        .bg(widgets::fade(theme.muted, 0.2))
                }
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        not_toggle(element_id("not"), true, theme).on_click(cx.listener(
                            move |this, _, _, cx| {
                                edit(this, &unwrap_eid, &unwrap_path, &Edit::Unwrap, cx);
                            },
                        )),
                    )
                    .child(div().flex_1())
                    .children(remove),
            )
            .child(connector(child, false))
            .into_any_element();
    }

    let operator = operator_of(node);
    let children = flatten(node, operator);
    let op_eid = eid.to_owned();
    let op_path = path.clone();
    let operator_select = select(
        view,
        format!("kb-op-{eid}-{key}"),
        operator,
        vec![("and".into(), "and".into()), ("or".into(), "or".into())],
        None,
        Some(96.),
        move |this, value, cx| {
            let next = if value == "or" { "or" } else { "and" };
            edit(this, &op_eid, &op_path, &Edit::Operator(next), cx);
        },
        theme,
        cx,
    );
    let add_eid = eid.to_owned();
    let add_path = path.clone();
    let group_eid = eid.to_owned();
    let group_path = path.clone();
    let rows: Vec<AnyElement> = children
        .iter()
        .enumerate()
        .map(|(index, child)| {
            let mut child_path = path.clone();
            child_path.push(index);
            let editor = node_editor(
                view,
                eid,
                child,
                child_path,
                Some((path.clone(), Some(index))),
                theme,
                cx,
            );
            connector(editor, !nested)
        })
        .collect();
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .rounded(dp(8.))
        .border_1()
        .map(|box_| {
            if nested {
                box_.border_color(widgets::fade(theme.border, 0.7))
                    .bg(widgets::fade(theme.background, 0.55))
            } else {
                box_.border_color(widgets::fade(theme.border, 0.6))
                    .bg(widgets::fade(theme.muted, 0.1))
            }
        })
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(operator_select)
                .child(
                    compact_button(
                        element_id("add-condition"),
                        t("Condition"),
                        false,
                        false,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        edit(this, &add_eid, &add_path, &Edit::AddCondition, cx);
                    })),
                )
                .child(
                    compact_button(element_id("add-group"), t("Group"), false, false, theme)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            edit(this, &group_eid, &group_path, &Edit::AddGroup, cx);
                        })),
                )
                .child(div().flex_1())
                .children(remove),
        )
        .child(div().flex().flex_col().gap_2().children(rows))
        .into_any_element()
}

fn add_root(view: &mut SettingsView, eid: &str, group_kind: bool, cx: &mut Context<SettingsView>) {
    let addition = if group_kind {
        default_group("or")
    } else {
        ident(DEFAULT_VARIABLE)
    };
    let next = match current(view, eid) {
        None => addition,
        Some(value) => json!({ "type": "and", "left": value, "right": addition }),
    };
    commit(view, eid, Some(next), cx);
}

/// `WhenExpressionBuilder`.
fn builder(
    view: &mut SettingsView,
    eid: &str,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let value = current(view, eid);
    let text = view
        .scratch
        .get(&text_key(eid))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| value.as_ref().map(expression).unwrap_or_default());
    let parse_error = !text.trim().is_empty() && parse(text.trim()).is_none();
    let unknown_names = if parse_error {
        Vec::new()
    } else {
        value.as_ref().map(unknown).unwrap_or_default()
    };
    let field_eid = eid.to_owned();
    let field = view.bare_text_field(
        &input_id(eid),
        &text,
        t("Always"),
        window,
        cx,
        move |this, next, cx| {
            let parsed = if next.trim().is_empty() {
                Some(None)
            } else {
                parse(next.trim()).map(Some)
            };
            if let Some(draft) = this.scratch.get_mut(&draft_key(&field_eid)) {
                match parsed {
                    Some(ast) => {
                        draft["when"] = ast.unwrap_or(Value::Null);
                        draft["valid"] = Value::Bool(true);
                    }
                    None => draft["valid"] = Value::Bool(false),
                }
            }
            this.scratch.insert(text_key(&field_eid), Value::from(next));
            cx.notify();
        },
    );
    let warning = (!unknown_names.is_empty()).then(|| {
        let label = if unknown_names.len() == 1 {
            tr!("Unknown condition: {condition}", condition = unknown_names[0])
        } else {
            tr!("Unknown conditions: {conditions}", conditions = unknown_names.join(", "))
        };
        let _ = label;
        div()
            .id(SharedString::from(format!("kb-when-{eid}-unknown")))
            .flex()
            .items_center()
            .justify_center()
            .size(dp(18.))
            .child(icon("triangle-alert", dp(14.), theme.warning))
            .tip(
                t("T3 Code does not recognize this condition yet. It can still be saved, but it may not match unless the runtime provides it."),
            )
    });
    let input = widgets::field(theme, None)
        .w_full()
        .h(dp(30.))
        .px(dp(9.))
        .gap_1()
        .font_family(crate::prefs::mono_font())
        .text_xs()
        .when(parse_error, |field| {
            field.border_color(widgets::fade(theme.destructive, 0.36))
        })
        .child(div().flex_1().min_w_0().child(field))
        .children(warning);
    let root_condition_eid = eid.to_owned();
    let root_group_eid = eid.to_owned();
    let header = div()
        .flex()
        .items_start()
        .justify_between()
        .gap_3()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(t("When")),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .child(
                    compact_button(
                        SharedString::from(format!("kb-when-{eid}-root-condition")),
                        t("Condition"),
                        false,
                        parse_error,
                        theme,
                    )
                    .when(!parse_error, |button| {
                        button.on_click(cx.listener(move |this, _, _, cx| {
                            add_root(this, &root_condition_eid, false, cx);
                        }))
                    }),
                )
                .child({
                    let eid = root_group_eid.clone();
                    compact_button(
                        SharedString::from(format!("kb-when-{eid}-root-group")),
                        t("Group"),
                        false,
                        parse_error,
                        theme,
                    )
                    .when(!parse_error, |button| {
                        button.on_click(
                            cx.listener(move |this, _, _, cx| add_root(this, &eid, true, cx)),
                        )
                    })
                }),
        );
    let visual: AnyElement = match &value {
        Some(node) => node_editor(
            view,
            eid,
            node,
            Vec::new(),
            Some((Vec::new(), None)),
            theme,
            cx,
        ),
        None => {
            let condition_eid = eid.to_owned();
            let group_eid = eid.to_owned();
            div()
                .p_3()
                .rounded(radius())
                .border_1()
                .border_color(widgets::fade(theme.border, 0.8))
                .bg(widgets::fade(theme.muted, 0.15))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            compact_button(
                                SharedString::from(format!("kb-when-{eid}-empty-condition")),
                                t("Condition"),
                                true,
                                false,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| add_root(this, &condition_eid, false, cx),
                            )),
                        )
                        .child(
                            compact_button(
                                SharedString::from(format!("kb-when-{eid}-empty-group")),
                                t("Group"),
                                false,
                                false,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| add_root(this, &group_eid, true, cx),
                            )),
                        ),
                )
                .into_any_element()
        }
    };
    div()
        .flex()
        .flex_col()
        .gap_3()
        .w(dp(544.))
        .child(header)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(dp(6.))
                .child(input)
                .when(parse_error, |block| {
                    block.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(dp(6.))
                            .text_size(dp(11.))
                            .text_color(theme.error_foreground)
                            .child(icon("circle-x", dp(14.), theme.error_foreground))
                            .child(t(PARSE_ERROR)),
                    )
                }),
        )
        .child(div().relative().child(visual).when(parse_error, |block| {
            block.child(
                div()
                    .id(SharedString::from(format!("kb-when-{eid}-blocked")))
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .rounded(dp(8.))
                    .border_1()
                    .border_color(widgets::fade(theme.destructive, 0.3))
                    .bg(widgets::fade(theme.background, 0.85))
                    .occlude()
                    .text_xs()
                    .text_color(theme.error_foreground)
                    .child(t("Fix the expression above to continue editing visually.")),
            )
        }))
        .into_any_element()
}

/// `WhenClauseControl`: the expression (or "Always") with a chevron; opens the builder.
/// `ensure_draft` seeds the row's draft before the first edit.
pub fn control(
    view: &mut SettingsView,
    eid: &str,
    when_now: &str,
    ensure_draft: impl Fn(&mut SettingsView) + 'static,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = menu_id(eid);
    let open = view.open_menu.as_ref() == Some(&id);
    let hover = theme.accent;
    let foreground = theme.foreground;
    let trigger_id = id.clone();
    let trigger = div()
        .id(SharedString::from(format!("{id}-trigger")))
        .map(|trigger| widgets::tabbed(trigger, theme))
        .flex()
        .flex_shrink(1.)
        .min_w_0()
        .items_center()
        .gap_1()
        .h(dp(20.))
        .px(dp(6.))
        .rounded(dp(4.))
        .text_size(dp(11.))
        .font_family(crate::prefs::mono_font())
        .font_weight(FontWeight::MEDIUM)
        .text_color(if when_now.is_empty() {
            theme.muted_foreground
        } else {
            theme.foreground
        })
        .cursor_pointer()
        .hover(move |style| style.bg(hover).text_color(foreground))
        .when(open, |trigger| trigger.bg(theme.accent))
        .on_click(cx.listener(move |this, _, _, cx| {
            ensure_draft(this);
            this.scratch.remove("kb-submenu");
            this.toggle_menu(trigger_id.clone(), cx);
        }))
        .child(
            div()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(if when_now.is_empty() {
                    t("Always").to_owned()
                } else {
                    when_now.to_owned()
                }),
        )
        .child(icon(
            "chevron-down",
            dp(14.),
            widgets::fade(
                if when_now.is_empty() {
                    theme.muted_foreground
                } else {
                    theme.foreground
                },
                0.6,
            ),
        ));
    let popover = open.then(|| {
        let content = builder(view, eid, theme, window, cx);
        let close_eid = eid.to_owned();
        deferred(
            anchored().snap_to_window_with_margin(dp(8.)).child(
                div().pt(dp(26.)).child(
                    crate::menu::popover(theme)
                        .id(SharedString::from(format!("{id}-popover")))
                        .p_4()
                        .on_mouse_down_out(
                            cx.listener(move |this, _, _, cx| close(this, &close_eid, cx)),
                        )
                        .child(content),
                ),
            ),
        )
        .with_priority(1)
    });
    div()
        .relative()
        .flex()
        .min_w_0()
        .child(trigger)
        .children(popover)
        .into_any_element()
}
