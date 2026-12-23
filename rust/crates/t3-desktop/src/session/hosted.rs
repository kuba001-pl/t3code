//! A second session on the main one's connections: fixed on one thread, so the chat view and the
//! composer can show it beside something else, or on one machine, for the pages of Settings. It
//! copies what the main session reads from the servers and sends its own commands.

use std::rc::Rc;

use gpui_kit::{Context, Entity};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ServerKey;

use super::{Selection, Session};

impl Session {
    pub fn hosted(host: Entity<Self>, thread: ThreadId, cx: &mut Context<Self>) -> Self {
        Self::beside(host, Selection::Thread(thread), 0, cx)
    }

    /// Reads as `server`, with only its projects and threads.
    pub fn of_machine(host: Entity<Self>, server: ServerKey, cx: &mut Context<Self>) -> Self {
        Self::beside(host, Selection::None, server, cx)
    }

    fn beside(
        host: Entity<Self>,
        selection: Selection,
        server: ServerKey,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&host, |this, host, cx| this.mirror(&host, cx))
            .detach();
        let mut session = Self::disconnected(cx);
        session.host = Some(host.clone());
        session.selection = selection;
        session.current = server;
        if session.selection != Selection::None {
            session.current = host.read(cx).current;
        }
        session.mirror(&host, cx);
        session
    }

    fn mirror(&mut self, host: &Entity<Self>, cx: &mut Context<Self>) {
        let host = host.read(cx);
        let was_connected = self.client().is_some();
        let mut changed = false;
        if self.machines.len() != host.machines.len()
            || !(self.machines.iter().zip(&host.machines))
                .all(|(ours, theirs)| Rc::ptr_eq(ours, theirs))
        {
            changed = true;
            self.machines.clone_from(&host.machines);
        }
        self.config_version = host.config_version;
        let fixed_machine = self.selection == Selection::None;
        if self.shell_version != host.shell_version {
            changed = true;
            self.shell_version = host.shell_version;
            if fixed_machine {
                self.shell = host.shell_of(self.current);
            } else {
                self.shell.clone_from(&host.shell);
            }
        }
        if !fixed_machine {
            self.follow_selection();
        }
        if let Selection::Thread(id) = &self.selection
            && !was_connected
            && self.client().is_some()
        {
            let id = id.clone();
            self.open_visit = Some(id.clone());
            self.open_thread(id, cx);
        }
        if changed {
            self.visit_open_thread(cx);
            cx.notify();
        }
    }
}
