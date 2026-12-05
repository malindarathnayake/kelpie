//! Fork: the system meter lane (spec 0.3.5 §3–§4).
//!
//! Reports go only to shell clients that subscribed on the endpoint control
//! lane; pane rows only to those with the panel open. The worker runs only
//! while `[system] enabled = true` and samples only while someone is
//! interested.
//!
//! The owner-private public IP has its own subscription and update kind. It
//! goes only to active shells that subscribed to it, is never logged, and is
//! looked up only while `[system] public_ip` is on and such a shell exists.

use std::sync::atomic::AtomicU64;
use std::time::Instant;

use super::*;
use crate::protocol::system_stats::{SystemIpDocument, SystemStatsInterest, SystemStatsUpdate};
use crate::system_stats::model::HostStatsReport;
use crate::system_stats::worker::{PaneRoot, Readers, SystemSettings, SystemStatsWorker};

/// Builds the readers a new worker samples with.
pub(crate) type SystemReadersFactory = Box<dyn Fn() -> Box<dyn Readers> + Send>;

pub(super) fn system_readers() -> SystemReadersFactory {
    Box::new(|| Box::new(crate::system_stats::host::PlatformReaders::new()))
}

/// Increases with every update this process sends, across worker restarts.
static REVISION: AtomicU64 = AtomicU64::new(0);

/// Shortest gap between pane root walks driven by ordinary events while pane
/// rows are wanted. Subscribe and broadcast walk at once.
const ROOTS_WALK_GAP: Duration = Duration::from_secs(1);

/// Counts toward the meter and receives its reports: an active shell surface
/// that asked for something.
fn interested(client: &crate::server::clients::ClientConnection) -> Option<SystemStatsInterest> {
    (client.is_active_shell_client() && client.system_stats_interest != SystemStatsInterest::Off)
        .then_some(client.system_stats_interest)
}

impl HeadlessServer {
    /// Starts, reloads or stops the worker to match the `[system]` section in
    /// effect. Turning the meter off tells interested clients.
    pub(super) fn reconcile_system_stats(&mut self) {
        let wanted = SystemSettings::from_config(&self.app.system_config);
        match (wanted, self.system_stats.as_mut()) {
            (None, None) => {}
            (None, Some(_)) => {
                self.system_stats = None;
                self.broadcast_system_stats();
                self.broadcast_system_ip();
            }
            (Some(settings), Some(worker)) => {
                if worker.reload(settings) {
                    self.broadcast_system_ip();
                }
            }
            (Some(settings), None) => {
                let notify = self.system_stats_notify(|| ServerEvent::SystemStatsChanged);
                let ip_notify = self.system_stats_notify(|| ServerEvent::SystemIpChanged);
                match SystemStatsWorker::start_with_ip(
                    settings,
                    (self.system_stats_readers)(),
                    notify,
                    ip_notify,
                ) {
                    Ok(worker) => {
                        crate::system_stats::register(&worker);
                        self.system_stats = Some(worker);
                        self.sync_system_stats_subscribers();
                        self.sync_system_ip_subscribers();
                        self.sync_system_stats_panes(true);
                    }
                    Err(error) => warn!(err = %error, "failed to start system stats worker"),
                }
            }
        }
    }

    /// Queues `event` for the server thread; false when the queue is full (the
    /// worker tries again).
    fn system_stats_notify(
        &self,
        event: fn() -> ServerEvent,
    ) -> crate::system_stats::worker::Notify {
        let tx = self.server_event_tx.clone();
        Box::new(move || {
            match tx.try_send(event()) {
                Ok(()) => true,
                // A queued change already makes the server send the latest.
                Err(mpsc::error::TrySendError::Full(_)) => false,
                Err(mpsc::error::TrySendError::Closed(_)) => true,
            }
        })
    }

    /// A shell set its interest. Answers with the current report at once,
    /// `{enabled: false}` while the meter is off.
    pub(super) fn subscribe_system_stats(&mut self, client_id: u64, interest: SystemStatsInterest) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        if !client.is_shell_client() {
            return;
        }
        let interest = match interest {
            SystemStatsInterest::Unknown => SystemStatsInterest::Summary,
            other => other,
        };
        let changed = client.system_stats_interest != interest;
        client.system_stats_interest = interest;
        if changed {
            debug!(client_id, ?interest, "system_stats.subscribe");
            self.sync_system_stats_subscribers();
            self.sync_system_stats_panes(true);
        }
        self.send_system_stats_now(client_id);
    }

    /// The surface of a shell turned active or inactive.
    pub(super) fn system_stats_surface_changed(&mut self, client_id: u64, active: bool) {
        let Some(client) = self.clients.get(&client_id) else {
            return;
        };
        if client.system_stats_interest == SystemStatsInterest::Off {
            return;
        }
        self.sync_system_stats_subscribers();
        if active {
            self.sync_system_stats_panes(true);
        }
        self.send_system_stats_now(client_id);
    }

    /// Sends one client the current report for its interest, or withdraws an
    /// unsent one when it wants nothing (or its surface is inactive).
    fn send_system_stats_now(&mut self, client_id: u64) {
        let Some(client) = self.clients.get(&client_id) else {
            return;
        };
        let Some(interest) = interested(client) else {
            if let Some(writer) = &client.writer {
                writer.control.discard_latest_meter();
            }
            return;
        };
        let report = self.system_stats_report();
        if let Some(message) = system_stats_message(&report, interest) {
            self.send_meter_to_client(client_id, &message);
        }
    }

    /// Meter frames replace an unsent one instead of queuing behind it.
    fn send_meter_to_client(&mut self, client_id: u64, message: &ServerMessage) {
        let framed = match Self::frame_server_message(message) {
            Ok(framed) => framed,
            Err(error) => {
                warn!(client_id, err = %error, "system stats update not framed");
                return;
            }
        };
        let Some(writer) = self.clients.get(&client_id).and_then(|c| c.writer.as_ref()) else {
            return;
        };
        if writer.control.send_latest_meter(framed).is_err() {
            debug!(client_id, "client writer closed during system stats send");
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    /// Sends the current report to every interested shell, pane rows only to
    /// those with the panel open.
    pub(super) fn broadcast_system_stats(&mut self) {
        self.sync_system_stats_panes(true);
        let interested: Vec<(u64, SystemStatsInterest)> = self
            .clients
            .iter()
            .filter_map(|(&client_id, client)| Some((client_id, interested(client)?)))
            .collect();
        if interested.is_empty() {
            return;
        }
        let report = self.system_stats_report();
        let mut summary = None;
        let mut detail = None;
        for (client_id, interest) in interested {
            let slot = if interest == SystemStatsInterest::Detail {
                &mut detail
            } else {
                &mut summary
            };
            if slot.is_none() {
                *slot = Some(system_stats_message(&report, interest));
            }
            if let Some(Some(message)) = slot.as_ref() {
                let message = message.clone();
                self.send_meter_to_client(client_id, &message);
            }
        }
    }

    pub(super) fn sync_system_stats_subscribers(&self) {
        let Some(worker) = &self.system_stats else {
            return;
        };
        let (mut subscribers, mut detail) = (0, 0);
        for client in self.clients.values() {
            match interested(client) {
                None => {}
                Some(SystemStatsInterest::Detail) => {
                    subscribers += 1;
                    detail += 1;
                }
                _ => subscribers += 1,
            }
        }
        worker.set_subscribers(subscribers, detail);
    }

    /// Keeps the worker's pane list current while pane rows are wanted; does
    /// nothing otherwise, so an idle meter costs no pane walk per event.
    /// Unforced walks (after ordinary events) run at most once per
    /// [`ROOTS_WALK_GAP`].
    pub(super) fn sync_system_stats_panes(&self, force: bool) {
        let Some(worker) = &self.system_stats else {
            return;
        };
        if !worker.detail_wanted() || !worker.roots_walk_due(Instant::now(), ROOTS_WALK_GAP, force)
        {
            return;
        }
        worker.set_panes(self.system_stats_pane_roots());
    }

    fn system_stats_pane_roots(&self) -> Vec<PaneRoot> {
        let state = &self.app.state;
        let mut roots = Vec::new();
        for (ws_idx, workspace) in state.workspaces.iter().enumerate() {
            for tab in &workspace.tabs {
                for pane_id in tab.layout.pane_ids() {
                    let Some(public_id) = self.app.public_pane_id(ws_idx, pane_id) else {
                        continue;
                    };
                    let pid = workspace
                        .runtime_for_pane_in_tab(&self.app.terminal_runtimes, tab, pane_id)
                        .and_then(|runtime| runtime.live_child_pid());
                    roots.push(PaneRoot {
                        pane_id: public_id,
                        pid,
                    });
                }
            }
        }
        roots
    }

    /// A shell subscribed to the public IP, or withdrew. A subscribe is
    /// answered with the current document at once (no address while off or
    /// unknown); a withdrawal is not answered, the client drops its copy.
    pub(super) fn subscribe_system_ip(&mut self, client_id: u64, subscribed: bool) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        if !client.is_shell_client() {
            return;
        }
        if std::mem::replace(&mut client.system_ip_subscribed, subscribed) != subscribed {
            debug!(client_id, subscribed, "system_ip.subscribe");
            self.sync_system_ip_subscribers();
        }
        if subscribed {
            self.send_system_ip_now(client_id);
        }
    }

    /// The surface of a shell turned active or inactive: only active
    /// surfaces count, and one turning active gets the current document.
    pub(super) fn system_ip_surface_changed(&mut self, client_id: u64, active: bool) {
        if !self
            .clients
            .get(&client_id)
            .is_some_and(|client| client.system_ip_subscribed)
        {
            return;
        }
        self.sync_system_ip_subscribers();
        if active {
            self.send_system_ip_now(client_id);
        }
    }

    fn send_system_ip_now(&mut self, client_id: u64) {
        if !self.clients.get(&client_id).is_some_and(ip_subscriber) {
            return;
        }
        if let Some(message) = system_ip_message(&self.system_ip_document()) {
            self.send_to_client(client_id, message);
        }
    }

    /// Sends the current document to every active subscribed shell, never
    /// to any other connection.
    pub(super) fn broadcast_system_ip(&mut self) {
        let subscribed: Vec<u64> = self
            .clients
            .iter()
            .filter(|(_, client)| ip_subscriber(client))
            .map(|(&client_id, _)| client_id)
            .collect();
        if subscribed.is_empty() {
            return;
        }
        let Some(message) = system_ip_message(&self.system_ip_document()) else {
            return;
        };
        for client_id in subscribed {
            self.send_to_client(client_id, message.clone());
        }
    }

    pub(super) fn sync_system_ip_subscribers(&self) {
        if let Some(worker) = &self.system_stats {
            let count = self.clients.values().filter(|c| ip_subscriber(c)).count();
            worker.set_ip_subscribers(count);
        }
    }

    /// With the meter off: no address, under a new generation so it
    /// supersedes whatever the client holds.
    fn system_ip_document(&self) -> SystemIpDocument {
        match &self.system_stats {
            Some(worker) => worker.ip_document(),
            None => SystemIpDocument {
                generation: crate::system_stats::public_ip::next_generation(),
                ..SystemIpDocument::default()
            },
        }
    }

    fn system_stats_report(&self) -> Arc<HostStatsReport> {
        match &self.system_stats {
            Some(worker) => worker.report(),
            None => Arc::new(HostStatsReport::disabled()),
        }
    }
}

/// Receives the public IP: an active shell surface that subscribed to it.
fn ip_subscriber(client: &crate::server::clients::ClientConnection) -> bool {
    client.is_active_shell_client() && client.system_ip_subscribed
}

/// The document never reaches a log: a failure is reported without it.
fn system_ip_message(document: &SystemIpDocument) -> Option<ServerMessage> {
    match document.update_message() {
        Ok(message) => Some(message),
        Err(_) => {
            warn!("system ip update not sent");
            None
        }
    }
}

fn system_stats_message(
    report: &HostStatsReport,
    interest: SystemStatsInterest,
) -> Option<ServerMessage> {
    let update = SystemStatsUpdate {
        revision: REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
        server_now_ms: None,
        report: crate::system_stats::report_for(report, interest == SystemStatsInterest::Detail),
    };
    let now = crate::account_usage::worker::now_ms().max(0) as u64;
    match update.update_message(now) {
        Ok(message) => Some(message),
        Err(error) => {
            warn!(err = %error, "system stats update not sent");
            None
        }
    }
}
