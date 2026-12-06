//! Fork: "restart agents" review dialog (0.3.5 spec 04, D4). The server plans; this dialog
//! shows one row per agent pane, lets the owner tick up to the pane cap (Claude rows start
//! ticked) and sends the confirm, naming the plan it was shown, on the client control lane.
//! The server re-checks every pane, runs them one at a time and reports progress back to
//! every window that watches the run.

use super::*;
use crate::api::schema::restart::{
    AgentRestartAction, AgentRestartOutcome, AgentRestartPlan, AgentRestartReason,
    AgentRestartRunReport,
};
use crate::protocol::agent_restart::{PlanDocument, PlanRequest, RunRequest};

/// Agents the dialog plans for. agy rows show why they are skipped until its live test.
const DIALOG_AGENTS: &[&str] = &["claude", "codex", "agy"];
/// Rows of this agent start ticked.
const PRESELECTED_AGENT: &str = "claude";
/// A server that has not answered the plan request by then does not support restart.
const PLAN_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AgentRestartRow {
    pub(super) pane_id: String,
    pub(super) workspace_label: String,
    pub(super) agent: String,
    /// None = restartable.
    pub(super) skip: Option<AgentRestartReason>,
    pub(super) delegated: bool,
    pub(super) ticked: bool,
}

#[derive(Debug)]
pub(super) struct ClientAgentRestartOverlay {
    pub(super) endpoint_id: ClientEndpointId,
    pub(super) rows: Vec<AgentRestartRow>,
    pub(super) run: Option<AgentRestartRunReport>,
    pub(super) cursor: usize,
    /// Waiting for the server's plan (since `loading_since`).
    pub(super) loading: bool,
    pub(super) loading_since: Option<std::time::Instant>,
    /// The plan the server issued to this window; a confirm names it. None until a plan
    /// arrives and after it was used.
    pub(super) plan_id: Option<u64>,
    /// Most panes one run restarts, from the plan.
    pub(super) pane_cap: usize,
    pub(super) notice: Option<String>,
}

/// Owner-facing words for a skip, failure or evidence code.
pub(super) fn reason_label(reason: AgentRestartReason) -> &'static str {
    use AgentRestartReason as R;
    match reason {
        R::Verified => "resumed",
        R::Pending => "resuming",
        R::Mismatch => "other session",
        R::Blocked => "waiting for you",
        R::Working => "busy",
        R::NotReady => "not ready",
        R::DraftNotClean => "prompt not empty",
        R::NoSession => "no session id",
        R::InvalidSessionId => "unsafe session id",
        R::UnsupportedAgent => "not supported",
        R::AgentUnverified => "awaits live test",
        R::Cap => "over pane cap",
        R::SessionChanged => "session changed",
        R::NoShell => "no shell to return to",
        R::OwnerInput => "you typed",
        R::PaneGone => "pane gone",
        R::ExitRejected => "exit refused",
        R::ExitTimeout => "did not exit",
        R::RelaunchNotReady => "shell not ready",
        R::StartError => "start failed",
        R::StartUnconfirmed => "start unconfirmed",
        R::Unknown => "unknown",
    }
}

/// Words for the dialog's answer to a confirm.
fn notice_text(notice: &str) -> String {
    match notice {
        "started" => "Restarting; panes go one at a time".to_owned(),
        "restart_running" => "A restart is already running".to_owned(),
        // Any skip reason can cause it (busy, edited, another session, you typed); the
        // reloaded plan shows which.
        "nothing_to_restart" => {
            "Nothing to restart: the ticked panes changed; press r to see why".to_owned()
        }
        "plan_stale" => "The plan is out of date; press r to reload it".to_owned(),
        other => format!("Restart refused: {other}"),
    }
}

impl AgentRestartRow {
    pub(super) fn restartable(&self) -> bool {
        self.skip.is_none()
    }
}

impl ClientAgentRestartOverlay {
    /// Replaces the rows from a server plan; ticks carry over by pane, up to the cap.
    fn apply_plan(&mut self, plan: AgentRestartPlan) {
        self.pane_cap = usize::try_from(plan.pane_cap).unwrap_or(usize::MAX);
        let mut ticks = 0usize;
        let rows = plan
            .panes
            .into_iter()
            .filter(|pane| pane.action != AgentRestartAction::Unknown)
            .map(|pane| {
                let restartable = pane.action == AgentRestartAction::Restart;
                let wanted = restartable
                    && self
                        .rows
                        .iter()
                        .find(|old| old.pane_id == pane.pane_id)
                        .map_or(pane.agent == PRESELECTED_AGENT, |old| old.ticked);
                let ticked = wanted && ticks < self.pane_cap;
                ticks += usize::from(ticked);
                AgentRestartRow {
                    pane_id: pane.pane_id,
                    workspace_label: pane.workspace_label,
                    agent: pane.agent,
                    skip: if restartable {
                        None
                    } else {
                        Some(pane.reason.unwrap_or(AgentRestartReason::Unknown))
                    },
                    delegated: pane.delegated,
                    ticked,
                }
            })
            .collect::<Vec<_>>();
        self.rows = rows;
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
    }

    pub(super) fn ticked_pane_ids(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|row| row.ticked && row.restartable())
            .map(|row| row.pane_id.clone())
            .collect()
    }

    pub(super) fn toggle_tick(&mut self, index: usize) {
        self.notice = None;
        let full = self.ticked_pane_ids().len() >= self.pane_cap;
        if let Some(row) = self.rows.get_mut(index).filter(|row| row.restartable()) {
            if !row.ticked && full {
                self.notice = Some(format!(
                    "At most {} panes per run; untick one first",
                    self.pane_cap
                ));
                return;
            }
            row.ticked = !row.ticked;
        }
    }

    /// The row's status: progress while the run that includes it is active, otherwise its
    /// current eligibility, with the last run's result for the pane after it.
    pub(super) fn row_status(&self, row: &AgentRestartRow) -> String {
        let entry = self.run.as_ref().and_then(|run| {
            run.panes
                .iter()
                .find(|entry| entry.pane_id == row.pane_id)
                .map(|entry| (run.active, entry))
        });
        let outcome = |entry: &crate::api::schema::restart::AgentRestartRunPane| match entry.reason
        {
            Some(reason) => format!("{} · {}", entry.outcome.as_str(), reason_label(reason)),
            None => entry.outcome.as_str().to_owned(),
        };
        if let Some((true, entry)) = entry {
            return outcome(entry);
        }
        let current = match row.skip {
            None if row.delegated => "restart · ends delegation".to_owned(),
            None => "restart".to_owned(),
            Some(reason) => format!("skip · {}", reason_label(reason)),
        };
        match entry {
            Some((false, entry)) => format!("{current} (last run: {})", outcome(entry)),
            _ => current,
        }
    }

    pub(super) fn summary(&self) -> String {
        if self.loading {
            return "Asking the server for the plan…".to_owned();
        }
        if let Some(run) = self.run.as_ref().filter(|run| run.active) {
            let done = run
                .panes
                .iter()
                .filter(|entry| {
                    !matches!(
                        entry.outcome,
                        AgentRestartOutcome::Queued | AgentRestartOutcome::Exiting
                    )
                })
                .count();
            return format!("Restarting: {done} of {} done", run.panes.len());
        }
        let picks = self.ticked_pane_ids().len();
        let restartable = self.rows.iter().filter(|row| row.restartable()).count();
        if self.rows.is_empty() {
            "No idle Claude, Codex or agy pane to restart".to_owned()
        } else {
            format!("{picks} of {restartable} restartable panes ticked")
        }
    }
}

/// One-line result of a finished run, for the notice after the dialog closed.
fn run_result_line(run: &AgentRestartRunReport) -> String {
    let count = |outcome| {
        run.panes
            .iter()
            .filter(|entry| entry.outcome == outcome)
            .count()
    };
    format!(
        "restart agents: {} restarted, {} skipped, {} failed",
        count(AgentRestartOutcome::Restarted),
        count(AgentRestartOutcome::Skipped),
        count(AgentRestartOutcome::Failed),
    )
}

impl ClientShellState {
    pub(super) fn open_agent_restart_overlay(&mut self, outcome: &mut ClientShellInput) {
        self.overlay = Some(ClientShellOverlay::AgentRestart(
            ClientAgentRestartOverlay {
                endpoint_id: self.active_endpoint_id.clone(),
                rows: Vec::new(),
                run: None,
                cursor: 0,
                loading: false,
                loading_since: None,
                plan_id: None,
                pane_cap: 0,
                notice: None,
            },
        ));
        if self.mode == ClientShellMode::Navigate {
            self.mode = self.copy_or_terminal_mode();
            self.navigate_workspace_id = None;
        }
        self.request_agent_restart_plan(outcome);
        outcome.repaint = true;
    }

    fn request_agent_restart_plan(&mut self, outcome: &mut ClientShellInput) {
        if let Some(ClientShellOverlay::AgentRestart(dialog)) = self.overlay.as_mut() {
            dialog.loading = true;
            dialog.loading_since = Some(std::time::Instant::now());
        }
        let request = PlanRequest {
            agents: DIALOG_AGENTS
                .iter()
                .map(|agent| agent.to_string())
                .collect(),
        };
        let Ok(data) = serde_json::to_string(&request) else {
            return;
        };
        outcome.requests.push(ClientMessage::EndpointControl {
            kind: crate::protocol::agent_restart::PLAN_REQUEST_KIND.into(),
            data,
        });
    }

    pub(super) fn route_agent_restart_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) {
        let Some(ClientShellOverlay::AgentRestart(dialog)) = self.overlay.as_mut() else {
            return;
        };
        outcome.repaint = true;
        let last = dialog.rows.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Enter => self.accept_agent_restart(outcome),
            KeyCode::Up | KeyCode::Char('k') => dialog.cursor = dialog.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => dialog.cursor = (dialog.cursor + 1).min(last),
            KeyCode::Char(' ') => {
                let cursor = dialog.cursor;
                dialog.toggle_tick(cursor);
            }
            KeyCode::Char('r') => {
                dialog.notice = None;
                self.request_agent_restart_plan(outcome);
            }
            _ => outcome.repaint = false,
        }
    }

    /// Sends the ticked panes; the server re-checks each one before it is touched.
    pub(super) fn accept_agent_restart(&mut self, outcome: &mut ClientShellInput) {
        let active = self.active_endpoint_id.clone();
        let Some(ClientShellOverlay::AgentRestart(dialog)) = self.overlay.as_mut() else {
            return;
        };
        outcome.repaint = true;
        if dialog.endpoint_id != active {
            self.overlay = None;
            self.receive_endpoint_unavailable("Machine changed; open restart agents again".into());
            return;
        }
        if dialog.loading {
            return;
        }
        if dialog.run.as_ref().is_some_and(|run| run.active) {
            dialog.notice = Some(notice_text("restart_running"));
            return;
        }
        let pane_ids = dialog.ticked_pane_ids();
        if pane_ids.is_empty() {
            dialog.notice = Some("Nothing ticked; space ticks the selected row".to_owned());
            return;
        }
        // The last frame drew no row (the window is too short for the list): the owner
        // could not review what would be confirmed.
        if dialog.plan_id.is_some() && self.hits.agent_restart_rows.is_empty() {
            dialog.notice = Some("Window too small to list the panes; enlarge it first".to_owned());
            return;
        }
        let Some(plan_id) = dialog.plan_id.take() else {
            // The plan was used by an earlier run: show a fresh one before confirming.
            dialog.notice = Some("Plan reloaded; review it and press ↵ again".to_owned());
            self.request_agent_restart_plan(outcome);
            return;
        };
        let request = RunRequest {
            plan_id: Some(plan_id),
            pane_ids,
        };
        let Ok(data) = serde_json::to_string(&request) else {
            return;
        };
        dialog.notice = Some("Sent; waiting for the server…".to_owned());
        outcome.requests.push(ClientMessage::EndpointControl {
            kind: crate::protocol::agent_restart::RUN_KIND.into(),
            data,
        });
    }

    /// A plan or progress document from `endpoint_id`. Returns true when it changed what
    /// is shown.
    pub(crate) fn receive_agent_restart(
        &mut self,
        endpoint_id: &ClientEndpointId,
        document: PlanDocument,
    ) -> bool {
        let PlanDocument {
            plan,
            plan_id,
            notice,
        } = document;
        let finished_run = plan.run.clone().filter(|run| !run.active);
        if let Some(ClientShellOverlay::AgentRestart(dialog)) = self.overlay.as_mut() {
            if &dialog.endpoint_id == endpoint_id {
                // Progress documents carry the run only; keep the rows then.
                if plan_id.is_some() {
                    dialog.apply_plan(plan.clone());
                    dialog.plan_id = plan_id;
                    dialog.loading = false;
                    dialog.loading_since = None;
                }
                dialog.run = plan.run;
                if let Some(notice) = notice {
                    dialog.notice = Some(notice_text(&notice));
                } else if let Some(run) = finished_run.as_ref() {
                    dialog.notice = Some(run_result_line(run));
                }
                if let Some(run) = finished_run {
                    self.agent_restart_notified = Some(run.started_at_ms);
                }
                return true;
            }
        }
        // Dialog closed: tell the owner once when a run they started finished.
        if notice.is_none() {
            if let Some(run) = finished_run {
                if self.agent_restart_notified != Some(run.started_at_ms) {
                    self.agent_restart_notified = Some(run.started_at_ms);
                    self.copy_feedback = Some(crate::app::state::CopyFeedback {
                        message: run_result_line(&run),
                    });
                    self.copy_feedback_deadline =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(8));
                    return true;
                }
            }
        }
        false
    }

    /// A plan request the server never answered: an older server ignores the control,
    /// so the dialog says restart is not available instead of loading for ever.
    pub(crate) fn tick_agent_restart(&mut self, now: std::time::Instant) -> bool {
        let Some(ClientShellOverlay::AgentRestart(dialog)) = self.overlay.as_mut() else {
            return false;
        };
        if !dialog.loading
            || dialog
                .loading_since
                .is_none_or(|since| now.saturating_duration_since(since) < PLAN_REQUEST_TIMEOUT)
        {
            return false;
        }
        dialog.loading = false;
        dialog.loading_since = None;
        dialog.notice = Some("This server does not support restart agents".to_owned());
        true
    }

    /// A click on a dialog row selects it and toggles its tick.
    pub(super) fn click_agent_restart_row(&mut self, point: (u16, u16)) -> bool {
        let Some(index) = self
            .hits
            .agent_restart_rows
            .iter()
            .find(|(rect, _)| super::contains(*rect, point))
            .map(|(_, index)| *index)
        else {
            return false;
        };
        if let Some(ClientShellOverlay::AgentRestart(dialog)) = self.overlay.as_mut() {
            dialog.cursor = index;
            dialog.toggle_tick(index);
        }
        true
    }
}
