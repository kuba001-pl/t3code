//! The icons of the MCP servers T3 hands to agents (`McpServerIconsContext.tsx`): asked for once
//! per machine, because a tool call only names its server.

use std::collections::HashMap;

use gpui_kit::Context;
use serde_json::json;

use super::{Machine, Session};

impl Machine {
    pub fn tool_server_icon(&self, server: &str) -> Option<&str> {
        let icons = self.tool_server_icons.as_ref()?;
        if icons.is_empty() {
            return None;
        }
        icons.get(&server.to_lowercase()).map(String::as_str)
    }
}

impl Session {
    /// Part of Labs: without the gateway nothing is asked.
    pub fn load_tool_server_icons(&mut self, cx: &mut Context<Self>) {
        let on = self.server_settings["mcpGatewayEnabled"].as_bool() == Some(true);
        if !on || self.tool_server_icons.is_some() || self.client().is_none() {
            return;
        }
        self.tool_server_icons = Some(HashMap::new());
        let server = self.key;
        self.rpc_on(
            server,
            "mcpGateway.serverIcons",
            json!({}),
            cx,
            move |this, result, cx| {
                let machine = this.machine_mut(server);
                match result {
                    Ok(answer) => {
                        let icons = answer["icons"].as_object().into_iter().flatten();
                        let icons = icons.filter_map(|(name, logo)| {
                            Some((name.to_lowercase(), logo.as_str()?.to_owned()))
                        });
                        machine.tool_server_icons = Some(icons.collect());
                    }
                    Err(_) => machine.tool_server_icons = None,
                }
                let thread = this.thread.clone();
                thread.update(cx, |_, cx| cx.notify());
            },
        );
    }
}
