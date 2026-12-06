//! Fork: "restart agents" on the client control lane (0.3.5 spec 04, D4). Plans and runs
//! are answered only to an active attached shell client; the run itself lives in `App`.

use super::*;
use crate::protocol::agent_restart::{PlanDocument, PlanRequest, RunRequest, PLAN_KIND};

impl HeadlessServer {
    fn agent_restart_client_allowed(&self, client_id: u64) -> bool {
        self.clients
            .get(&client_id)
            .is_some_and(ClientConnection::is_active_shell_client)
    }

    fn send_agent_restart_document(&mut self, client_id: u64, document: &PlanDocument) {
        let data = match serde_json::to_string(document) {
            Ok(data) => data,
            Err(error) => {
                warn!(client_id, err = %error, "agent restart plan not sent");
                return;
            }
        };
        self.send_to_client(
            client_id,
            ServerMessage::EndpointControl {
                kind: PLAN_KIND.into(),
                data: data.into(),
            },
        );
    }

    /// Answers a plan request from an attached shell with a plan issued to that
    /// connection; anyone else is ignored.
    pub(super) fn answer_agent_restart_plan(&mut self, client_id: u64, request: &PlanRequest) {
        if !self.agent_restart_client_allowed(client_id) {
            return;
        }
        let Some(agents) = crate::app::parse_restart_agents(&request.agents) else {
            return;
        };
        let (plan, plan_id) = self.app.issue_agent_restart_plan(client_id, &agents);
        self.send_agent_restart_document(
            client_id,
            &PlanDocument {
                plan,
                plan_id: Some(plan_id),
                notice: None,
            },
        );
    }

    /// The owner confirmed a run in an attached window. Refused during a live handoff, from
    /// any other client, without a plan issued to this connection, and while a run is
    /// active. Returns true when panes may change.
    pub(super) fn start_agent_restart_for_client(
        &mut self,
        client_id: u64,
        request: &RunRequest,
    ) -> bool {
        if self.handoff_in_progress || !self.agent_restart_client_allowed(client_id) {
            return false;
        }
        let started = match request.plan_id {
            Some(plan_id) => self
                .app
                .start_agent_restart(client_id, plan_id, &request.pane_ids),
            None => Err(crate::app::RestartStartError::PlanStale),
        };
        let notice = match started {
            Ok(_) => "started",
            Err(error) => error.code(),
        };
        let changed = started.is_ok() && self.app.advance_agent_restart(Instant::now());
        let plan = self.app.agent_restart_progress();
        self.send_agent_restart_document(
            client_id,
            &PlanDocument {
                plan,
                plan_id: None,
                notice: Some(notice.to_string()),
            },
        );
        changed
    }

    /// Scheduled tick: moves an active run forward and tells the windows watching it,
    /// also when only a relaunched pane's resume evidence changed (it can settle after
    /// the run finished). Returns true when the run moved.
    pub(super) fn advance_agent_restart(&mut self, now: Instant) -> bool {
        self.app.refresh_agent_restart_tracking(now);
        let advanced = self.app.agent_restart_active() && self.app.advance_agent_restart(now);
        let evidence_changed = self.app.take_agent_restart_evidence_change(now);
        if !advanced && !evidence_changed {
            return false;
        }
        let document = PlanDocument {
            plan: self.app.agent_restart_progress(),
            plan_id: None,
            notice: None,
        };
        for client_id in self.app.agent_restart_observers() {
            if self.agent_restart_client_allowed(client_id) {
                self.send_agent_restart_document(client_id, &document);
            }
        }
        advanced
    }
}
