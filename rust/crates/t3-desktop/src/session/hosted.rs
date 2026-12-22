//! A second session on the main one's connection, fixed on one thread, so the chat view and the
//! composer can show that thread beside something else. It copies what the main session reads
//! from the server and sends its own commands.

use gpui_kit::{Context, Entity};
use t3_client::t3_protocol::common::ThreadId;

use super::{Selection, Session};

impl Session {
    pub fn hosted(host: Entity<Self>, thread: ThreadId, cx: &mut Context<Self>) -> Self {
        cx.observe(&host, |this, host, cx| this.mirror(&host, cx))
            .detach();
        let mut session = Self::disconnected(cx);
        session.host = Some(host.clone());
        session.selection = Selection::Thread(thread);
        session.mirror(&host, cx);
        session
    }

    fn mirror(&mut self, host: &Entity<Self>, cx: &mut Context<Self>) {
        let host = host.read(cx);
        let reconnected = self.client.is_none() && host.client.is_some();
        let mut changed = self.client.is_some() != host.client.is_some()
            || self.connection != host.connection
            || self.reconnect_warning != host.reconnect_warning;
        self.client.clone_from(&host.client);
        self.connection.clone_from(&host.connection);
        self.reconnect_warning = host.reconnect_warning;
        if self.config_version != host.config_version {
            changed = true;
            self.config_version = host.config_version;
            self.server_url.clone_from(&host.server_url);
            self.media.clone_from(&host.media);
            self.providers.clone_from(&host.providers);
            self.environment_label.clone_from(&host.environment_label);
            self.environment_id.clone_from(&host.environment_id);
            self.capabilities.clone_from(&host.capabilities);
            self.keybindings.clone_from(&host.keybindings);
            self.favorites.clone_from(&host.favorites);
            self.snooze_presets.clone_from(&host.snooze_presets);
            self.server_settings.clone_from(&host.server_settings);
            self.server_config.clone_from(&host.server_config);
        }
        if self.shell_version != host.shell_version {
            changed = true;
            self.shell_version = host.shell_version;
            self.shell.clone_from(&host.shell);
        }
        if let Selection::Thread(id) = &self.selection
            && reconnected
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
