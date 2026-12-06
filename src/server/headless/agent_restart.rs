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

    /// Answers a plan request from an attached shell; anyone else is ignored.
    pub(super) fn answer_agent_restart_plan(&mut self, client_id: u64, request: &PlanRequest) {
        if !self.agent_restart_client_allowed(client_id) {
            return;
        }
        let Some(agents) = crate::app::parse_restart_agents(&request.agents) else {
            return;
        };
        let plan = self.app.agent_restart_plan(&agents);
        self.send_agent_restart_document(client_id, &PlanDocument { plan, notice: None });
    }

    /// The owner confirmed a run in an attached window. Refused during a live handoff, from
    /// any other client, and while a run is active. Returns true when panes may change.
    pub(super) fn start_agent_restart_for_client(
        &mut self,
        client_id: u64,
        request: &RunRequest,
    ) -> bool {
        if self.handoff_in_progress || !self.agent_restart_client_allowed(client_id) {
            return false;
        }
        let started =
            self.app
                .start_agent_restart(&request.agents, &request.pane_ids, Some(client_id));
        let notice = match started {
            Ok(_) => "started",
            Err(error) => error.code(),
        };
        let changed = started.is_ok() && self.app.advance_agent_restart(Instant::now());
        let agents = crate::app::parse_restart_agents(&request.agents).unwrap_or_default();
        let plan = self.app.agent_restart_plan(&agents);
        self.send_agent_restart_document(
            client_id,
            &PlanDocument {
                plan,
                notice: Some(notice.to_string()),
            },
        );
        changed
    }

    /// Scheduled tick: moves an active run forward and tells the client that started it.
    pub(super) fn advance_agent_restart(&mut self, now: Instant) -> bool {
        if !self.app.agent_restart_active() || !self.app.advance_agent_restart(now) {
            return false;
        }
        if let Some(client_id) = self
            .app
            .agent_restart_requester()
            .filter(|client_id| self.agent_restart_client_allowed(*client_id))
        {
            let plan = self.app.agent_restart_plan(&[]);
            // Only the run matters to the progress view; the plan is recomputed on open.
            self.send_agent_restart_document(client_id, &PlanDocument { plan, notice: None });
        }
        true
    }
}
