//! Fork: the account usage lane (spec 0.3.1 §3 server side, §4.1, §9 S6).
//!
//! Documents go only to shell clients that subscribed on the private client
//! lane; nothing here touches pane env, the API, snapshots or persistence.

use super::*;

impl HeadlessServer {
    /// Starts, reloads or stops the worker to match the `[usage]` section in
    /// effect. Turning usage off tells subscribers. `reloaded` marks a config
    /// reload, which also lifts the agy spend latch of a new worker.
    pub(super) fn reconcile_account_usage(&mut self, reloaded: bool) {
        let wanted = crate::account_usage::UsageSettings::from_config(&self.app.usage_config);
        // The pane mask first, so a reload that turns `active_agents_only`
        // on never starts from a stale one.
        self.sync_account_usage_active();
        match (wanted, self.account_usage.as_mut()) {
            (None, None) => {}
            (None, Some(_)) => {
                self.account_usage = None;
                // Other servers sharing the usage folder stop too (they may
                // still hold settings from before this change).
                let now = crate::account_usage::worker::now_ms();
                if let Err(error) = crate::account_usage::history::write_opt_out(
                    &crate::account_usage::history::usage_dir(),
                    now,
                ) {
                    warn!(err = %error, "account usage opt-out not recorded");
                }
                self.broadcast_account_usage();
            }
            (Some(settings), Some(worker)) => worker.reload(settings),
            (Some(settings), None) => {
                let tx = self.server_event_tx.clone();
                let notify: crate::account_usage::worker::Notify =
                    Box::new(
                        move || match tx.try_send(ServerEvent::AccountUsageChanged) {
                            Ok(()) => true,
                            // A queued change already makes the server send the
                            // latest document.
                            Err(mpsc::error::TrySendError::Full(_)) => false,
                            Err(mpsc::error::TrySendError::Closed(_)) => true,
                        },
                    );
                self.account_usage = crate::account_usage::AccountUsageWorker::start_system(
                    settings.clone(),
                    notify,
                );
                if reloaded {
                    if let Some(worker) = self.account_usage.as_mut() {
                        worker.reload(settings);
                    }
                }
                self.sync_account_usage_subscribers();
                self.sync_account_usage_active();
            }
        }
    }

    /// Which agents have a pane open, for `usage.active_agents_only`; one
    /// flag per agent kind, no pane ids or names reach the worker.
    pub(super) fn sync_account_usage_active(&self) {
        use crate::detect::Agent;
        let Some(worker) = &self.account_usage else {
            return;
        };
        if !self.app.usage_config.active_agents_only {
            // Not scanned while off; turning it on starts from nothing open.
            worker.set_active(false, false, false);
            return;
        }
        let (mut claude, mut codex, mut agy) = (false, false, false);
        for terminal in self.app.state.terminals.values() {
            match terminal.effective_known_agent() {
                Some(Agent::Claude) => claude = true,
                Some(Agent::Codex) => codex = true,
                Some(Agent::Antigravity) => agy = true,
                _ => {}
            }
        }
        worker.set_active(claude, codex, agy);
    }

    fn account_usage_message(&self) -> Option<ServerMessage> {
        let document = match &self.account_usage {
            Some(worker) => worker.document(),
            None => Arc::new(crate::account_usage::off_document()),
        };
        let now = crate::account_usage::worker::now_ms().max(0) as u64;
        match document.update_message(now) {
            Ok(message) => Some(message),
            Err(error) => {
                warn!(err = %error, "account usage document not sent");
                None
            }
        }
    }

    pub(super) fn subscribe_account_usage(&mut self, client_id: u64, refresh: bool) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        if !client.is_shell_client() {
            return;
        }
        let newly = !client.account_usage_subscribed;
        client.account_usage_subscribed = true;
        if newly {
            debug!(client_id, "account_usage.subscribe");
            self.sync_account_usage_subscribers();
        }
        if refresh {
            if let Some(worker) = &self.account_usage {
                worker.request_refresh();
            }
        }
        if let Some(message) = self.account_usage_message() {
            self.send_to_client(client_id, message);
        }
    }

    /// Sends the current document to every subscribed shell, never to an
    /// unsubscribed or terminal client.
    pub(super) fn broadcast_account_usage(&mut self) {
        let subscribed: Vec<u64> = self
            .clients
            .iter()
            .filter(|(_, client)| client.is_shell_client() && client.account_usage_subscribed)
            .map(|(&client_id, _)| client_id)
            .collect();
        if subscribed.is_empty() {
            return;
        }
        let Some(message) = self.account_usage_message() else {
            return;
        };
        for client_id in subscribed {
            self.send_to_client(client_id, message.clone());
        }
    }

    pub(super) fn sync_account_usage_subscribers(&self) {
        if let Some(worker) = &self.account_usage {
            let count = self
                .clients
                .values()
                .filter(|client| client.account_usage_subscribed)
                .count();
            worker.set_subscribers(count);
        }
    }
}
