//! The workflow runs about an issue or a pull request, on that item's own view
//! (`WorkflowRunsAbout.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::Value;
use t3_client::t3_protocol::shell::ServerKey;

use super::feed::{state_word, workflow_chip};
use super::model::{self, Node, Snapshot};
use super::runs::xs;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::ui::theme;

pub struct RunsAbout {
    session: Entity<Session>,
    /// The machine `item`'s project is on.
    server: ServerKey,
    item: Value,
    nodes: Vec<Node>,
}

impl RunsAbout {
    pub fn new(session: Entity<Session>) -> Self {
        Self {
            session,
            server: ServerKey::default(),
            item: Value::Null,
            nodes: Vec::new(),
        }
    }

    /// Reads the runs about `item` (`WorkflowRunsAboutInput`).
    pub fn show(&mut self, server: ServerKey, item: Value, cx: &mut Context<Self>) {
        if self.item != item {
            self.nodes.clear();
        }
        self.item = item.clone();
        self.server = server;
        let session = self.session.clone();
        if session.read(cx).machine(server).server_settings["workflowsEnabled"] != true {
            self.nodes.clear();
            return;
        }
        let this = cx.entity().downgrade();
        session.update(cx, |session, cx| {
            let asked = item.clone();
            session.rpc_on(server, "workflows.about", item, cx, move |_, result, cx| {
                let nodes = result
                    .ok()
                    .and_then(|mut about| {
                        about["workflows"] = Value::Array(Vec::new());
                        serde_json::from_value::<Snapshot>(about).ok()
                    })
                    .map(|snapshot| {
                        let roots = model::all_nodes(&snapshot);
                        let flat: Vec<Node> = roots
                            .iter()
                            .flat_map(|root| std::iter::once(root).chain(root.below()))
                            .cloned()
                            .collect();
                        flat
                    });
                let _ = this.update(cx, |this, cx| {
                    if let Some(nodes) = nodes.filter(|_| this.item == asked) {
                        this.nodes = nodes;
                        cx.notify();
                    }
                });
            });
        });
    }
}

impl Render for RunsAbout {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let list = div();
        if self.nodes.is_empty() {
            return list;
        }
        let hover = theme.accent.opacity(0.5);
        list.mt_3()
            .flex()
            .flex_col()
            .child(
                xs(theme.muted_foreground)
                    .font_weight(FontWeight::MEDIUM)
                    .mb_1()
                    .child(t("Workflow runs")),
            )
            .children(self.nodes.iter().enumerate().map(|(at, node)| {
                let run_id = node.run.run_id.clone();
                let question = node.questions.first().map(|question| question.view().title);
                xs(theme.foreground)
                    .id(("workflow-about", at))
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(dp(6.))
                    .when(at > 0, |row| row.mt(dp(2.)))
                    .px(dp(6.))
                    .py_1()
                    .rounded(dp(6.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let run_id = run_id.clone();
                        let server = this.server;
                        this.session.update(cx, |session, cx| {
                            session.show_workflow_run_on(server, run_id, cx);
                        });
                    }))
                    .child(workflow_chip(&node.run.workflow, &theme))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(node.run.title.clone()),
                    )
                    .children(question.map(|title| {
                        div()
                            .min_w_0()
                            .max_w(gpui_kit::relative(0.5))
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(title)
                    }))
                    .child(state_word(node, &theme))
            }))
    }
}
