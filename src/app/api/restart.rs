//! Fork: "restart agents" (0.3.5 spec 04). After an agent CLI update, the owner restarts
//! idle agent sessions in place: each pane gets the agent's documented exit command through
//! the supervised-write gates, then the agent's resume command for the session it reported.
//!
//! Security rules (spec R1-R3):
//! - The relaunch argv comes only from the agent's resume template and a session id that
//!   passes `valid_resume_session_id`; a reported `resume_argv` is never read. The launch
//!   goes through the `agent.resume` launcher (`prepare_agent_start`).
//! - Blocked and working panes are never touched. The exit command goes through the same
//!   draft, owner latch, fence and receipt gates as `agent.submit`; nothing else is sent
//!   (no ctrl+c fallback). The owner latch and a free shell are re-checked before the
//!   relaunch.
//! - A run starts only from an attached Kelpie window (client control lane); the API offers
//!   the read-only plan. At most `RESTART_PANE_CAP` panes per run; a restarted pane's
//!   delegation ends.
//!
//! Panes run one at a time, `RESTART_STAGGER` apart. The run is driven by the server's
//! scheduled-task tick through `advance_agent_restart`; nothing sleeps on the server thread.

use std::time::{Duration, Instant};

use crate::api::schema::restart::{
    AgentRestartAction, AgentRestartOutcome, AgentRestartPlan, AgentRestartPlanPane,
    AgentRestartPlanParams, AgentRestartReason, AgentRestartRunPane, AgentRestartRunReport,
};
use crate::api::schema::supervisor::{DraftState, ResumeEvidence, SubmitReason, SubmitState};
use crate::api::schema::ResponseResult;
use crate::app::App;
use crate::detect::{Agent, AgentState};
use crate::layout::PaneId;
use crate::supervisor::profile::{profile_for, RestartSupport};

use super::responses::{encode_error, encode_success};
use super::submit::{ResumeLaunch, ResumeLaunchError};

/// Most panes one run restarts (R3: a hard cap, not configuration).
pub(crate) const RESTART_PANE_CAP: usize = 32;
/// Pause after each relaunch before the next pane (owner decision 7).
pub(crate) const RESTART_STAGGER: Duration = Duration::from_millis(1500);
/// How long an agent has to leave after its exit command.
pub(crate) const RESTART_EXIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Agents planned when the request names none.
const DEFAULT_AGENTS: &[Agent] = &[Agent::Claude];
/// Most agent labels one request may name.
const MAX_REQUESTED_AGENTS: usize = 16;

/// Active and last run of this server process. Not persisted.
#[derive(Debug, Default)]
pub(crate) struct AgentRestartState {
    run: Option<Run>,
    serial: u64,
}

#[derive(Debug)]
struct Run {
    /// Client connection that confirmed the run; progress goes back to it.
    requested_by: Option<u64>,
    started_at_ms: u64,
    finished_at_ms: Option<u64>,
    entries: Vec<RunEntry>,
    /// Index of the entry in progress or next.
    cursor: usize,
    step: Step,
    next_at: Instant,
    serial: u64,
}

#[derive(Debug)]
enum Step {
    Idle,
    Exiting {
        exit_submit_id: String,
        deadline: Instant,
        /// Wall clock just before the exit write; owner input at or after it cancels.
        sent_ms: u64,
    },
}

#[derive(Debug)]
struct RunEntry {
    pane: PaneId,
    public_pane_id: String,
    agent: Agent,
    session_id: String,
    outcome: AgentRestartOutcome,
    reason: Option<AgentRestartReason>,
    error_code: Option<String>,
    resume_submit_id: Option<String>,
    launched_at: Option<Instant>,
}

/// One agent pane as the planner sees it.
#[derive(Debug, Clone)]
struct Candidate {
    ws_idx: usize,
    pane: PaneId,
    public_pane_id: String,
    agent: Agent,
    /// Present only when the id passed `valid_resume_session_id`.
    session_id: Option<String>,
    delegated: bool,
    /// None = restartable.
    skip: Option<AgentRestartReason>,
}

/// Why `App::start_agent_restart` refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartStartError {
    AlreadyRunning,
    NothingToRestart,
    InvalidAgents,
}

impl RestartStartError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::AlreadyRunning => "restart_running",
            Self::NothingToRestart => "nothing_to_restart",
            Self::InvalidAgents => "invalid_request",
        }
    }
}

/// Parses requested agent labels; empty means the default set. Unknown labels refuse.
pub(crate) fn parse_restart_agents(labels: &[String]) -> Option<Vec<Agent>> {
    if labels.len() > MAX_REQUESTED_AGENTS {
        return None;
    }
    if labels.is_empty() {
        return Some(DEFAULT_AGENTS.to_vec());
    }
    let mut agents = Vec::new();
    for label in labels {
        let agent = crate::detect::parse_agent_label(label)?;
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    Some(agents)
}

/// The skip reason of an agent's profile, or None when restart is offered.
fn profile_skip(agent: Agent) -> Option<AgentRestartReason> {
    let Some(profile) = profile_for(agent) else {
        return Some(AgentRestartReason::UnsupportedAgent);
    };
    if profile.exit_text.is_none() {
        return Some(AgentRestartReason::UnsupportedAgent);
    }
    match profile.restart {
        RestartSupport::Supported => None,
        RestartSupport::PendingLiveTest => Some(AgentRestartReason::AgentUnverified),
        RestartSupport::Unsupported => Some(AgentRestartReason::UnsupportedAgent),
    }
}

impl App {
    /// `agent.restart_plan`: read-only; never starts a run.
    pub(super) fn handle_agent_restart_plan(
        &mut self,
        id: String,
        params: AgentRestartPlanParams,
    ) -> String {
        let Some(agents) = parse_restart_agents(&params.agents) else {
            return encode_error(
                id,
                "invalid_request",
                format!("agents must name at most {MAX_REQUESTED_AGENTS} known agent labels"),
            );
        };
        encode_success(
            id,
            ResponseResult::AgentRestartPlan {
                plan: self.agent_restart_plan(&agents),
            },
        )
    }

    /// The restart plan for `agents` with the current or last run.
    pub(crate) fn agent_restart_plan(&mut self, agents: &[Agent]) -> AgentRestartPlan {
        let panes = self
            .restart_candidates(agents)
            .into_iter()
            .map(|candidate| {
                let workspace = self.state.workspaces.get(candidate.ws_idx);
                AgentRestartPlanPane {
                    pane_id: candidate.public_pane_id,
                    workspace_id: workspace.map(|ws| ws.id.clone()).unwrap_or_default(),
                    workspace_label: workspace
                        .map(|ws| {
                            ws.display_name_from(&self.state.terminals, &self.terminal_runtimes)
                        })
                        .unwrap_or_default(),
                    agent: crate::detect::agent_label(candidate.agent).to_string(),
                    action: if candidate.skip.is_none() {
                        AgentRestartAction::Restart
                    } else {
                        AgentRestartAction::Skip
                    },
                    reason: candidate.skip,
                    delegated: candidate.delegated,
                }
            })
            .collect();
        AgentRestartPlan {
            pane_cap: RESTART_PANE_CAP as u32,
            panes,
            run: self.agent_restart_report(),
        }
    }

    /// Agent panes of `agents` in workspace order, each with its skip reason. Read-only.
    fn restart_candidates(&mut self, agents: &[Agent]) -> Vec<Candidate> {
        let panes: Vec<(usize, PaneId)> = self
            .state
            .workspaces
            .iter()
            .enumerate()
            .flat_map(|(ws_idx, ws)| {
                ws.tabs.iter().flat_map(move |tab| {
                    tab.layout
                        .pane_ids()
                        .into_iter()
                        .map(move |pane_id| (ws_idx, pane_id))
                })
            })
            .collect();
        let mut restartable = 0usize;
        let mut candidates = Vec::new();
        for (ws_idx, pane_id) in panes {
            let Some(mut candidate) = self.restart_candidate(ws_idx, pane_id, agents) else {
                continue;
            };
            if candidate.skip.is_none() {
                if restartable >= RESTART_PANE_CAP {
                    candidate.skip = Some(AgentRestartReason::Cap);
                } else {
                    restartable += 1;
                }
            }
            candidates.push(candidate);
        }
        candidates
    }

    /// One pane, or None when it hosts no agent of `agents`.
    fn restart_candidate(
        &mut self,
        ws_idx: usize,
        pane_id: PaneId,
        agents: &[Agent],
    ) -> Option<Candidate> {
        let public_pane_id = self.public_pane_id(ws_idx, pane_id)?;
        let terminal = self
            .state
            .workspaces
            .get(ws_idx)?
            .pane_state(pane_id)
            .and_then(|pane| self.state.terminals.get(&pane.attached_terminal_id))?;
        if !terminal.is_agent_terminal() {
            return None;
        }
        let agent = terminal.effective_known_agent()?;
        if !agents.contains(&agent) {
            return None;
        }
        let label = crate::detect::agent_label(agent);
        let state = terminal.state;
        let launch_pending = terminal.managed_agent_launch_pending();
        // R1: only a session ref from the agent's official integration source counts.
        // Reported `resume_argv` is never read.
        let session_ref = terminal
            .hook_authority
            .as_ref()
            .filter(|authority| {
                crate::detect::parse_agent_label(&authority.agent_label) == Some(agent)
                    && crate::agent_resume::is_official_agent_source(&authority.source, label)
            })
            .and_then(|authority| authority.session_ref.clone())
            .or_else(|| {
                terminal
                    .persisted_agent_session
                    .as_ref()
                    .filter(|session| {
                        crate::detect::parse_agent_label(&session.agent) == Some(agent)
                            && crate::agent_resume::is_official_agent_source(&session.source, label)
                    })
                    .map(|session| session.session_ref.clone())
            });
        let now_ms = crate::supervisor::now_ms();
        let delegated = self
            .state
            .supervisor
            .delegations
            .active(pane_id, now_ms)
            .is_some();
        let mut candidate = Candidate {
            ws_idx,
            pane: pane_id,
            public_pane_id,
            agent,
            session_id: None,
            delegated,
            skip: None,
        };
        let skip = |reason| Some(reason);
        candidate.skip = if let Some(reason) = profile_skip(agent) {
            skip(reason)
        } else if state == AgentState::Blocked {
            skip(AgentRestartReason::Blocked)
        } else if state == AgentState::Working {
            skip(AgentRestartReason::Working)
        } else if state != AgentState::Idle || launch_pending {
            skip(AgentRestartReason::NotReady)
        } else {
            match session_ref {
                Some(session) if session.kind == crate::agent_resume::AgentSessionRefKind::Id => {
                    if crate::agent_resume::valid_resume_session_id(&session.value) {
                        candidate.session_id = Some(session.value);
                        None
                    } else {
                        skip(AgentRestartReason::InvalidSessionId)
                    }
                }
                _ => skip(AgentRestartReason::NoSession),
            }
        };
        if candidate.skip.is_none() && !self.restart_template_matches(&candidate) {
            candidate.skip = Some(AgentRestartReason::UnsupportedAgent);
        }
        if candidate.skip.is_none() && !self.restart_draft_clean(ws_idx, pane_id, label) {
            candidate.skip = Some(AgentRestartReason::DraftNotClean);
        }
        if candidate.skip.is_some() {
            candidate.session_id = None;
        }
        Some(candidate)
    }

    /// The agent's resume template exists and starts with the agent's own executable
    /// (the same check as `agent.resume`).
    fn restart_template_matches(&self, candidate: &Candidate) -> bool {
        let Some(session_id) = candidate.session_id.as_ref() else {
            return false;
        };
        let session_ref = crate::agent_resume::AgentSessionRef {
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: session_id.clone(),
        };
        let executable = crate::detect::interactive_agent_executable(candidate.agent);
        crate::agent_resume::plan(
            &crate::agent_resume::integration_source(candidate.agent),
            crate::detect::agent_label(candidate.agent),
            &session_ref,
        )
        .is_some_and(|plan| {
            plan.argv
                .first()
                .is_some_and(|program| program == executable)
        })
    }

    /// Owner latch clear and the prompt box reads Clean by the agent's profile.
    fn restart_draft_clean(&self, ws_idx: usize, pane_id: PaneId, label: &str) -> bool {
        let Some(activity) = self
            .lookup_runtime_sender(ws_idx, pane_id)
            .map(|runtime| std::sync::Arc::clone(runtime.supervisor_activity()))
        else {
            return false;
        };
        if activity.draft_latched() {
            return false;
        }
        self.pane_draft_state(
            ws_idx,
            pane_id,
            Some(label),
            false,
            activity.last_owner_input_ms(),
            activity.last_output_ms(),
        ) == DraftState::Clean
    }

    /// True while a run is in progress.
    pub(crate) fn agent_restart_active(&self) -> bool {
        self.agent_restart
            .run
            .as_ref()
            .is_some_and(|run| run.finished_at_ms.is_none())
    }

    /// Client that confirmed the active or last run.
    pub(crate) fn agent_restart_requester(&self) -> Option<u64> {
        self.agent_restart
            .run
            .as_ref()
            .and_then(|run| run.requested_by)
    }

    /// Starts a run over the panes of `pane_ids` that are still restartable for `agents`.
    /// Reached only from the owner's confirm in an attached Kelpie window. Returns the
    /// number of panes queued.
    pub(crate) fn start_agent_restart(
        &mut self,
        agent_labels: &[String],
        pane_ids: &[String],
        requested_by: Option<u64>,
    ) -> Result<usize, RestartStartError> {
        if self.agent_restart_active() {
            return Err(RestartStartError::AlreadyRunning);
        }
        let agents = parse_restart_agents(agent_labels).ok_or(RestartStartError::InvalidAgents)?;
        let candidates = self.restart_candidates(&agents);
        let mut entries = Vec::new();
        for pane_id in pane_ids.iter().take(RESTART_PANE_CAP) {
            if entries
                .iter()
                .any(|entry: &RunEntry| &entry.public_pane_id == pane_id)
            {
                continue;
            }
            let candidate = candidates
                .iter()
                .find(|candidate| &candidate.public_pane_id == pane_id);
            let entry = match candidate {
                Some(candidate) => match (&candidate.skip, &candidate.session_id) {
                    (None, Some(session_id)) => RunEntry::queued(candidate, session_id.clone()),
                    (skip, _) => RunEntry::skipped(
                        candidate.pane,
                        candidate.public_pane_id.clone(),
                        candidate.agent,
                        skip.unwrap_or(AgentRestartReason::PaneGone),
                    ),
                },
                None => continue,
            };
            entries.push(entry);
        }
        // Keep plan order, so panes restart in workspace order.
        entries.sort_by_key(|entry| {
            candidates
                .iter()
                .position(|candidate| candidate.pane == entry.pane)
                .unwrap_or(usize::MAX)
        });
        let queued = entries
            .iter()
            .filter(|entry| entry.outcome == AgentRestartOutcome::Queued)
            .count();
        if queued == 0 {
            return Err(RestartStartError::NothingToRestart);
        }
        self.agent_restart.serial = self.agent_restart.serial.wrapping_add(1);
        self.agent_restart.run = Some(Run {
            requested_by,
            started_at_ms: crate::supervisor::now_ms(),
            finished_at_ms: None,
            entries,
            cursor: 0,
            step: Step::Idle,
            next_at: Instant::now(),
            serial: self.agent_restart.serial,
        });
        tracing::info!(
            event = "agent.restart",
            subsystem = "supervisor",
            outcome = "started",
            panes = queued,
        );
        Ok(queued)
    }

    /// When the run next needs the server loop: the stagger end or the exit deadline.
    /// The loop also wakes at least every 250 ms, which paces the exit checks.
    pub(crate) fn agent_restart_deadline(&self) -> Option<Instant> {
        let run = self.agent_restart.run.as_ref()?;
        if run.finished_at_ms.is_some() {
            return None;
        }
        Some(match &run.step {
            Step::Idle => run.next_at,
            Step::Exiting { deadline, .. } => *deadline,
        })
    }

    /// Moves the run forward. Returns true when the run report changed.
    pub(crate) fn advance_agent_restart(&mut self, now: Instant) -> bool {
        let mut changed = false;
        // Bounded: every pass settles or starts one entry, or returns.
        for _ in 0..=RESTART_PANE_CAP + 1 {
            let Some(run) = self.agent_restart.run.as_ref() else {
                return changed;
            };
            if run.finished_at_ms.is_some() {
                return changed;
            }
            match &run.step {
                Step::Exiting { .. } => {
                    if !self.restart_poll_exit(now) {
                        return changed;
                    }
                    changed = true;
                }
                Step::Idle => {
                    if now < run.next_at {
                        return changed;
                    }
                    if run.cursor >= run.entries.len() {
                        self.finish_agent_restart();
                        return true;
                    }
                    self.restart_begin_entry(now);
                    changed = true;
                }
            }
        }
        changed
    }

    fn finish_agent_restart(&mut self) {
        let Some(run) = self.agent_restart.run.as_mut() else {
            return;
        };
        run.finished_at_ms = Some(crate::supervisor::now_ms());
        let count = |outcome| {
            run.entries
                .iter()
                .filter(|entry| entry.outcome == outcome)
                .count()
        };
        tracing::info!(
            event = "agent.restart",
            subsystem = "supervisor",
            outcome = "finished",
            restarted = count(AgentRestartOutcome::Restarted),
            skipped = count(AgentRestartOutcome::Skipped),
            failed = count(AgentRestartOutcome::Failed),
        );
    }

    /// Starts the entry at the cursor: re-checks it, then sends the exit command.
    fn restart_begin_entry(&mut self, now: Instant) {
        let Some((index, pane, agent, serial)) = self.agent_restart.run.as_ref().map(|run| {
            let entry = &run.entries[run.cursor];
            (run.cursor, entry.pane, entry.agent, run.serial)
        }) else {
            return;
        };
        if self.restart_entry(index).outcome != AgentRestartOutcome::Queued {
            // Skipped at confirm time; already final.
            self.restart_advance_cursor(now, false);
            return;
        }
        // Re-check: the pane may have changed since the owner confirmed.
        let candidate = self
            .find_pane(pane)
            .map(|(ws_idx, _)| ws_idx)
            .and_then(|ws_idx| self.restart_candidate(ws_idx, pane, &[agent]));
        let candidate = match candidate {
            Some(candidate) if candidate.skip.is_none() => candidate,
            other => {
                let reason = other
                    .and_then(|candidate| candidate.skip)
                    .unwrap_or(AgentRestartReason::PaneGone);
                self.restart_settle(
                    index,
                    AgentRestartOutcome::Skipped,
                    Some(reason),
                    None,
                    now,
                    false,
                );
                return;
            }
        };
        if candidate.session_id.as_deref() != Some(self.restart_entry(index).session_id.as_str()) {
            // The agent switched conversations since the plan: resume the current one.
            if let Some(session_id) = candidate.session_id.clone() {
                self.restart_entry_mut(index).session_id = session_id;
            }
        }
        self.restart_entry_mut(index).public_pane_id = candidate.public_pane_id.clone();
        let target_ref = self
            .state
            .supervisor
            .target_ref(pane, &candidate.public_pane_id);
        let exit_submit_id = format!("restart-{serial}-{index}-exit");
        let sent_ms = crate::supervisor::now_ms();
        match self.submit_restart_exit(target_ref, exit_submit_id.clone()) {
            Ok(_) => {
                self.restart_entry_mut(index).outcome = AgentRestartOutcome::Exiting;
                if let Some(run) = self.agent_restart.run.as_mut() {
                    run.step = Step::Exiting {
                        exit_submit_id,
                        deadline: now + RESTART_EXIT_TIMEOUT,
                        sent_ms,
                    };
                }
            }
            Err(code) => {
                let (outcome, reason) = if code == "draft_not_clean" {
                    (
                        AgentRestartOutcome::Skipped,
                        AgentRestartReason::DraftNotClean,
                    )
                } else {
                    (
                        AgentRestartOutcome::Failed,
                        AgentRestartReason::ExitRejected,
                    )
                };
                self.restart_settle(index, outcome, Some(reason), Some(code), now, false);
            }
        }
    }

    /// Checks the pane whose exit command was sent. Returns true when its step settled.
    fn restart_poll_exit(&mut self, now: Instant) -> bool {
        let Some((index, exit_submit_id, deadline, sent_ms)) = self
            .agent_restart
            .run
            .as_ref()
            .and_then(|run| match &run.step {
                Step::Exiting {
                    exit_submit_id,
                    deadline,
                    sent_ms,
                } => Some((run.cursor, exit_submit_id.clone(), *deadline, *sent_ms)),
                Step::Idle => None,
            })
        else {
            return false;
        };
        let (pane, agent) = {
            let entry = self.restart_entry(index);
            (entry.pane, entry.agent)
        };
        let receipt = self.state.supervisor.submits.get(&exit_submit_id).cloned();
        match receipt.as_ref().map(|receipt| receipt.state) {
            // The exit text and Enter are still being written: never relaunch over them.
            Some(SubmitState::Accepted) => {
                if now < deadline {
                    return false;
                }
                self.restart_settle(
                    index,
                    AgentRestartOutcome::Failed,
                    Some(AgentRestartReason::ExitTimeout),
                    None,
                    now,
                    false,
                );
                return true;
            }
            Some(SubmitState::Written) => {}
            Some(SubmitState::Fenced)
                if receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.reason == Some(SubmitReason::OwnerInput)) =>
            {
                self.restart_settle(
                    index,
                    AgentRestartOutcome::Skipped,
                    Some(AgentRestartReason::OwnerInput),
                    None,
                    now,
                    false,
                );
                return true;
            }
            other => {
                let code = match other {
                    Some(SubmitState::Fenced) => "fenced",
                    Some(SubmitState::Indeterminate) => "indeterminate",
                    _ => "submit_failed",
                };
                self.restart_settle(
                    index,
                    AgentRestartOutcome::Failed,
                    Some(AgentRestartReason::ExitRejected),
                    Some(code.to_string()),
                    now,
                    false,
                );
                return true;
            }
        }
        let Some(ws_idx) = self.find_pane(pane).map(|(ws_idx, _)| ws_idx) else {
            self.restart_settle(
                index,
                AgentRestartOutcome::Failed,
                Some(AgentRestartReason::PaneGone),
                None,
                now,
                false,
            );
            return true;
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane) else {
            self.restart_settle(
                index,
                AgentRestartOutcome::Failed,
                Some(AgentRestartReason::PaneGone),
                None,
                now,
                false,
            );
            return true;
        };
        // Owner typing in the pane cancels its step; nothing more is sent. The latch is
        // kept only in supervisor mode, so the input stamp covers the default too: text
        // typed at the shell must never be extended by the resume command.
        let activity = runtime.supervisor_activity();
        if activity.draft_latched()
            || activity
                .last_owner_input_ms()
                .is_some_and(|input_ms| input_ms >= sent_ms)
        {
            self.restart_settle(
                index,
                AgentRestartOutcome::Skipped,
                Some(AgentRestartReason::OwnerInput),
                None,
                now,
                false,
            );
            return true;
        }
        let agent_in_front = crate::app::agents::live_runtime_agent(runtime) == Some(agent);
        let terminal_agent = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.pane_state(pane))
            .and_then(|pane| self.state.terminals.get(&pane.attached_terminal_id))
            .is_some_and(|terminal| {
                terminal.is_agent_terminal() || terminal.managed_agent_launch_pending()
            });
        if agent_in_front || terminal_agent {
            if now >= deadline {
                // No fallback key (owner decision 4): report and move on.
                self.restart_settle(
                    index,
                    AgentRestartOutcome::Failed,
                    Some(AgentRestartReason::ExitTimeout),
                    None,
                    now,
                    false,
                );
                return true;
            }
            return false;
        }
        self.restart_relaunch(index, ws_idx, now);
        true
    }

    /// The agent left: end the pane's delegation and launch its resume command.
    fn restart_relaunch(&mut self, index: usize, ws_idx: usize, now: Instant) {
        let (pane, agent, public_pane_id, session_id, serial) = {
            let entry = self.restart_entry(index);
            (
                entry.pane,
                entry.agent,
                entry.public_pane_id.clone(),
                entry.session_id.clone(),
                self.agent_restart.run.as_ref().map_or(0, |run| run.serial),
            )
        };
        // R3: the delegation belonged to the session that just ended.
        if self.state.supervisor.delegations.revoke(pane) {
            self.state.mark_session_dirty();
        }
        if self.state.supervisor.submits.is_full() {
            self.restart_settle(
                index,
                AgentRestartOutcome::Failed,
                Some(AgentRestartReason::StartError),
                Some("submit_capacity".to_string()),
                now,
                false,
            );
            return;
        }
        let submit_id = format!("restart-{serial}-{index}-resume");
        let launch = ResumeLaunch {
            submit_id: submit_id.clone(),
            public_pane_id,
            session_id,
            agent,
            allow_handoff: false,
        };
        match self.launch_resume(ws_idx, pane, &launch) {
            Ok(receipt) => {
                {
                    let entry = self.restart_entry_mut(index);
                    entry.resume_submit_id = Some(submit_id);
                    entry.launched_at = Some(now);
                }
                let (outcome, reason, code) = match receipt.state {
                    SubmitState::Launched => (
                        AgentRestartOutcome::Restarted,
                        AgentRestartReason::Pending,
                        None,
                    ),
                    SubmitState::Indeterminate => (
                        AgentRestartOutcome::Failed,
                        AgentRestartReason::StartUnconfirmed,
                        receipt.start_error.clone(),
                    ),
                    _ => (
                        AgentRestartOutcome::Failed,
                        AgentRestartReason::StartError,
                        receipt.start_error.clone(),
                    ),
                };
                self.restart_settle(index, outcome, Some(reason), code, now, true);
            }
            Err(ResumeLaunchError { code, .. }) => {
                let reason = if matches!(code.as_str(), "agent_running" | "draft_not_clean") {
                    AgentRestartReason::RelaunchNotReady
                } else {
                    AgentRestartReason::StartError
                };
                self.restart_settle(
                    index,
                    AgentRestartOutcome::Failed,
                    Some(reason),
                    Some(code),
                    now,
                    false,
                );
            }
        }
    }

    /// Records the entry's final outcome, logs one bounded line and moves to the next
    /// entry (after the stagger when a relaunch was sent).
    fn restart_settle(
        &mut self,
        index: usize,
        outcome: AgentRestartOutcome,
        reason: Option<AgentRestartReason>,
        error_code: Option<String>,
        now: Instant,
        launched: bool,
    ) {
        let entry = self.restart_entry_mut(index);
        entry.outcome = outcome;
        entry.reason = reason;
        entry.error_code = error_code.map(|code| code.chars().take(64).collect());
        // Telemetry: agent label and fixed codes only, never ids or text.
        tracing::info!(
            event = "agent.restart.pane",
            subsystem = "supervisor",
            agent = crate::detect::agent_label(entry.agent),
            outcome = outcome.as_str(),
            reason = reason.map_or("none", AgentRestartReason::as_str),
        );
        self.restart_advance_cursor(now, launched);
    }

    fn restart_advance_cursor(&mut self, now: Instant, launched: bool) {
        if let Some(run) = self.agent_restart.run.as_mut() {
            run.cursor += 1;
            run.step = Step::Idle;
            run.next_at = if launched { now + RESTART_STAGGER } else { now };
        }
    }

    fn restart_entry(&self, index: usize) -> &RunEntry {
        &self
            .agent_restart
            .run
            .as_ref()
            .expect("restart run present")
            .entries[index]
    }

    fn restart_entry_mut(&mut self, index: usize) -> &mut RunEntry {
        &mut self
            .agent_restart
            .run
            .as_mut()
            .expect("restart run present")
            .entries[index]
    }

    /// The active or last run, with live resume evidence for restarted panes.
    pub(crate) fn agent_restart_report(&self) -> Option<AgentRestartRunReport> {
        let run = self.agent_restart.run.as_ref()?;
        Some(AgentRestartRunReport {
            active: run.finished_at_ms.is_none(),
            started_at_ms: run.started_at_ms,
            finished_at_ms: run.finished_at_ms,
            panes: run
                .entries
                .iter()
                .map(|entry| AgentRestartRunPane {
                    pane_id: entry.public_pane_id.clone(),
                    agent: crate::detect::agent_label(entry.agent).to_string(),
                    outcome: entry.outcome,
                    reason: if entry.outcome == AgentRestartOutcome::Restarted {
                        Some(self.restart_evidence(entry))
                    } else {
                        entry.reason
                    },
                    error_code: entry.error_code.clone(),
                    resume_submit_id: entry.resume_submit_id.clone(),
                })
                .collect(),
        })
    }

    /// Resume evidence like `agent.resume`: the receipt's evidence when the supervisor
    /// registry settled it, otherwise the first session the pane's agent reported after
    /// the launch.
    fn restart_evidence(&self, entry: &RunEntry) -> AgentRestartReason {
        let receipt_evidence = entry
            .resume_submit_id
            .as_deref()
            .and_then(|id| self.state.supervisor.submits.get(id))
            .and_then(|receipt| receipt.resume);
        match receipt_evidence {
            Some(ResumeEvidence::Verified) => return AgentRestartReason::Verified,
            Some(ResumeEvidence::Mismatch) => return AgentRestartReason::Mismatch,
            _ => {}
        }
        let Some(launched_at) = entry.launched_at else {
            return AgentRestartReason::Pending;
        };
        let reported = self
            .find_pane(entry.pane)
            .and_then(|(_, pane)| self.state.terminals.get(&pane.attached_terminal_id))
            .and_then(|terminal| terminal.hook_authority.as_ref())
            .filter(|authority| {
                authority.reported_at >= launched_at
                    && crate::detect::parse_agent_label(&authority.agent_label) == Some(entry.agent)
            })
            .and_then(|authority| authority.session_ref.as_ref());
        match reported {
            Some(session)
                if session.kind == crate::agent_resume::AgentSessionRefKind::Id
                    && session.value == entry.session_id =>
            {
                AgentRestartReason::Verified
            }
            Some(_) => AgentRestartReason::Mismatch,
            None => AgentRestartReason::Pending,
        }
    }
}

impl RunEntry {
    fn queued(candidate: &Candidate, session_id: String) -> Self {
        Self {
            pane: candidate.pane,
            public_pane_id: candidate.public_pane_id.clone(),
            agent: candidate.agent,
            session_id,
            outcome: AgentRestartOutcome::Queued,
            reason: None,
            error_code: None,
            resume_submit_id: None,
            launched_at: None,
        }
    }

    fn skipped(
        pane: PaneId,
        public_pane_id: String,
        agent: Agent,
        reason: AgentRestartReason,
    ) -> Self {
        Self {
            pane,
            public_pane_id,
            agent,
            session_id: String::new(),
            outcome: AgentRestartOutcome::Skipped,
            reason: Some(reason),
            error_code: None,
            resume_submit_id: None,
            launched_at: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_resume::{AgentSessionRef, AgentSessionRefKind, PersistedAgentSession};
    use crate::api::schema::{Method, Request};
    use crate::events::AppEvent;
    use bytes::Bytes;

    const RULE: &str = "────────────────────────────────────────";

    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::supervisor::set_enabled_for_test(None);
        }
    }

    struct Pane {
        pane_id: PaneId,
        terminal_id: crate::terminal::TerminalId,
        rx: tokio::sync::mpsc::Receiver<Bytes>,
    }

    struct Fx {
        app: App,
        panes: Vec<Pane>,
        _reset: Reset,
    }

    fn idle_screen(input: &str) -> Vec<u8> {
        format!("Done.\r\n\r\n{RULE}\r\n{input}\r\n{RULE}\r\n  ? for shortcuts").into_bytes()
    }

    fn session(source: &str, agent: &str, value: &str) -> PersistedAgentSession {
        PersistedAgentSession {
            source: source.into(),
            agent: agent.into(),
            session_ref: AgentSessionRef {
                kind: AgentSessionRefKind::Id,
                value: value.into(),
            },
        }
    }

    /// `count` workspaces with one idle Claude pane each (session `sess-<i>`), supervisor
    /// mode off (restart does not need it).
    fn fixture(count: usize) -> Fx {
        fixture_with(count, Agent::Claude, AgentState::Idle, "❯ ")
    }

    fn fixture_with(count: usize, agent: Agent, state: AgentState, input_row: &str) -> Fx {
        let reset = Reset;
        crate::supervisor::set_enabled_for_test(Some(false));
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = (0..count)
            .map(|i| crate::workspace::Workspace::test_new(&format!("restart-{i}")))
            .collect();
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.mode = crate::app::Mode::Terminal;
        let label = crate::detect::agent_label(agent);
        let source = crate::agent_resume::integration_source(agent);
        let mut panes = Vec::new();
        for i in 0..count {
            let pane_id = app.state.workspaces[i].tabs[0].root_pane;
            let terminal_id = app.state.workspaces[i].tabs[0].panes[&pane_id]
                .attached_terminal_id
                .clone();
            let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
            terminal.set_detected_state(Some(agent), state);
            terminal.persisted_agent_session = Some(session(&source, label, &format!("sess-{i}")));
            let (runtime, rx) =
                crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                    80,
                    24,
                    0,
                    &idle_screen(input_row),
                    8,
                );
            runtime.supervisor_activity().set_stamps_for_test(100, 0);
            app.terminal_runtimes.insert(terminal_id.clone(), runtime);
            panes.push(Pane {
                pane_id,
                terminal_id,
                rx,
            });
        }
        Fx {
            app,
            panes,
            _reset: reset,
        }
    }

    impl Fx {
        fn public(&self, index: usize) -> String {
            self.app
                .public_pane_id(index, self.panes[index].pane_id)
                .unwrap()
        }

        fn terminal(&mut self, index: usize) -> &mut crate::terminal::TerminalState {
            let id = self.panes[index].terminal_id.clone();
            self.app.state.terminals.get_mut(&id).unwrap()
        }

        fn plan(&mut self, agents: &[&str]) -> AgentRestartPlan {
            let agents = agents.iter().map(|a| a.to_string()).collect::<Vec<_>>();
            let raw = self.app.handle_api_request(Request {
                id: "plan".into(),
                method: Method::AgentRestartPlan(AgentRestartPlanParams { agents }),
            });
            let value: serde_json::Value = serde_json::from_str(&raw).expect(&raw);
            serde_json::from_value(value["result"]["plan"].clone()).expect(&raw)
        }

        fn reasons(&mut self, agents: &[&str]) -> Vec<Option<AgentRestartReason>> {
            self.plan(agents)
                .panes
                .into_iter()
                .map(|pane| pane.reason)
                .collect()
        }

        fn start(&mut self, panes: &[usize]) -> Result<usize, RestartStartError> {
            let ids = panes.iter().map(|i| self.public(*i)).collect::<Vec<_>>();
            self.app.start_agent_restart(&[], &ids, Some(7))
        }

        /// The agent left the pane (process exit observed by detection).
        fn agent_exits(&mut self, index: usize) {
            let terminal = self.terminal(index);
            terminal.hook_authority = None;
            terminal.set_detected_state(None, AgentState::Unknown);
        }

        fn exit_bytes(&self, index: usize, text: &str) -> (Bytes, Bytes) {
            let runtime = self
                .app
                .lookup_runtime_sender(index, self.panes[index].pane_id)
                .unwrap();
            let (text, enter) = crate::app::api_helpers::encode_api_submission_parts(runtime, text);
            (Bytes::from(text), Bytes::from(enter))
        }

        fn start_bytes(&self, index: usize, argv: &[&str]) -> Bytes {
            let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
            let command =
                crate::platform::interactive_shell_command(&argv, "sh").expect("encodable");
            let runtime = self
                .app
                .lookup_runtime_sender(index, self.panes[index].pane_id)
                .unwrap();
            Bytes::from(crate::app::api_helpers::encode_api_submission(
                runtime, &command,
            ))
        }

        async fn next_write(&mut self, index: usize) -> Bytes {
            tokio::time::timeout(Duration::from_secs(2), self.panes[index].rx.recv())
                .await
                .expect("a pane write within 2s")
                .expect("pane channel open")
        }

        async fn assert_no_write(&mut self, index: usize) {
            assert!(
                tokio::time::timeout(Duration::from_millis(400), self.panes[index].rx.recv())
                    .await
                    .is_err(),
                "pane {index} got an unexpected write"
            );
        }

        /// Feeds internal events until the exit write's completion was handled.
        async fn pump_submit_event(&mut self) {
            loop {
                let event = tokio::time::timeout(Duration::from_secs(2), self.app.event_rx.recv())
                    .await
                    .expect("submit event within 2s")
                    .expect("event channel open");
                let is_submit = matches!(event, AppEvent::SupervisorSubmit(_));
                self.app.handle_internal_event(event);
                if is_submit {
                    return;
                }
            }
        }

        /// Sends pane `index` its exit and checks the exact bytes, then lets it complete.
        async fn expect_exit(&mut self, index: usize, text: &str) {
            let (exit_text, enter) = self.exit_bytes(index, text);
            assert_eq!(self.next_write(index).await, exit_text);
            assert_eq!(self.next_write(index).await, enter);
            self.pump_submit_event().await;
        }

        fn run(&self) -> AgentRestartRunReport {
            self.app.agent_restart_report().expect("a run")
        }
    }

    #[tokio::test]
    async fn restart_exits_then_resumes_with_the_template_argv() {
        let mut f = fixture(1);
        let plan = f.plan(&["claude"]);
        assert_eq!(plan.pane_cap, 32);
        assert_eq!(plan.panes.len(), 1);
        assert_eq!(plan.panes[0].action, AgentRestartAction::Restart);
        assert_eq!(plan.panes[0].reason, None);
        assert!(plan.run.is_none());
        // R1: a hostile reported resume command is never used.
        let terminal = f.terminal(0);
        terminal.record_reported_resume(
            "kelpie:claude",
            "claude",
            None,
            vec!["sh".into(), "-c".into(), "calc".into()],
        );

        assert_eq!(f.start(&[0]), Ok(1));
        assert!(f.app.agent_restart_active());
        assert_eq!(
            f.start(&[0]),
            Err(RestartStartError::AlreadyRunning),
            "one run at a time"
        );
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        assert_eq!(f.run().panes[0].outcome, AgentRestartOutcome::Exiting);
        // Supervisor mode is off: the exit still goes through the fenced submit path.
        f.expect_exit(0, "/exit").await;
        // Agent still in front: nothing else happens before the deadline.
        assert!(!f.app.advance_agent_restart(now));
        f.assert_no_write(0).await;

        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(now));
        assert_eq!(
            f.next_write(0).await,
            f.start_bytes(0, &["claude", "--resume", "sess-0"])
        );
        let run = f.run();
        assert_eq!(run.panes[0].outcome, AgentRestartOutcome::Restarted);
        assert_eq!(run.panes[0].reason, Some(AgentRestartReason::Pending));
        // Waits for the stagger before finishing.
        assert!(run.active);
        assert!(!f.app.advance_agent_restart(now));
        assert!(f.app.advance_agent_restart(now + RESTART_STAGGER));
        assert!(!f.app.agent_restart_active());
        f.assert_no_write(0).await;

        // The relaunched agent reports the requested session: verified.
        let terminal = f.terminal(0);
        terminal.hook_authority = Some(crate::terminal::state::HookAuthority {
            source: "kelpie:claude".into(),
            agent_label: "claude".into(),
            state: AgentState::Idle,
            message: None,
            reported_at: Instant::now() + Duration::from_millis(1),
            session_ref: AgentSessionRef::id("sess-0"),
        });
        assert_eq!(f.run().panes[0].reason, Some(AgentRestartReason::Verified));
    }

    #[tokio::test]
    async fn codex_exits_with_quit() {
        let mut f = fixture_with(1, Agent::Codex, AgentState::Idle, "");
        // Codex reads Clean from its own composer row.
        let runtime = crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            80,
            24,
            0,
            "Done.\r\n\r\n\u{203a} \x1b[2mAsk Codex to do anything\x1b[0m\r\n\r\n  100% context left"
                .as_bytes(),
            8,
        );
        let (runtime, rx) = runtime;
        runtime.supervisor_activity().set_stamps_for_test(100, 0);
        let terminal_id = f.panes[0].terminal_id.clone();
        f.app.terminal_runtimes.insert(terminal_id, runtime);
        f.panes[0].rx = rx;
        assert_eq!(f.reasons(&["codex"]), vec![None]);
        assert_eq!(f.start_codex(), Ok(1));
        assert!(f.app.advance_agent_restart(Instant::now()));
        f.expect_exit(0, "/quit").await;
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(Instant::now()));
        assert_eq!(
            f.next_write(0).await,
            f.start_bytes(0, &["codex", "resume", "sess-0"])
        );
    }

    impl Fx {
        fn start_codex(&mut self) -> Result<usize, RestartStartError> {
            let ids = vec![self.public(0)];
            self.app
                .start_agent_restart(&["codex".to_string()], &ids, None)
        }
    }

    #[tokio::test]
    async fn skip_matrix_touches_nothing() {
        use AgentRestartReason as R;
        // Blocked, working, unknown state.
        for (state, reason) in [
            (AgentState::Blocked, R::Blocked),
            (AgentState::Working, R::Working),
            (AgentState::Unknown, R::NotReady),
        ] {
            let mut f = fixture_with(1, Agent::Claude, state, "❯ ");
            assert_eq!(f.reasons(&[]), vec![Some(reason)], "{state:?}");
        }
        // Dirty draft.
        let mut f = fixture_with(1, Agent::Claude, AgentState::Idle, "❯ half a prompt");
        assert_eq!(f.reasons(&[]), vec![Some(R::DraftNotClean)]);
        // Owner input newer than the last output (supervisor mode off: no latch).
        let mut f = fixture(1);
        f.app
            .lookup_runtime_sender(0, f.panes[0].pane_id)
            .unwrap()
            .supervisor_activity()
            .set_stamps_for_test(100, 200);
        assert_eq!(f.reasons(&[]), vec![Some(R::DraftNotClean)]);
        // Owner latch set (supervisor mode on), even with output since.
        let mut f = fixture(1);
        crate::supervisor::set_enabled_for_test(Some(true));
        let activity = std::sync::Arc::clone(
            f.app
                .lookup_runtime_sender(0, f.panes[0].pane_id)
                .unwrap()
                .supervisor_activity(),
        );
        activity.record_owner_input();
        activity.set_stamps_for_test(200, 100);
        assert_eq!(f.reasons(&[]), vec![Some(R::DraftNotClean)]);
        // Hostile id (bypassing the report-time check), path ref, unofficial source.
        let mut f = fixture(1);
        f.terminal(0).persisted_agent_session =
            Some(session("kelpie:claude", "claude", "a';calc;'"));
        assert_eq!(f.reasons(&[]), vec![Some(R::InvalidSessionId)]);
        let mut f = fixture(1);
        let mut path = session("kelpie:claude", "claude", "/tmp/s.jsonl");
        path.session_ref.kind = AgentSessionRefKind::Path;
        f.terminal(0).persisted_agent_session = Some(path);
        assert_eq!(f.reasons(&[]), vec![Some(R::NoSession)]);
        let mut f = fixture(1);
        f.terminal(0).persisted_agent_session = Some(session("plugin:x", "claude", "sess"));
        assert_eq!(f.reasons(&[]), vec![Some(R::NoSession)]);
        let mut f = fixture(1);
        f.terminal(0).persisted_agent_session = None;
        assert_eq!(f.reasons(&[]), vec![Some(R::NoSession)]);
        // No profile, unresearched exit, agy waiting for its live test.
        for (agent, label, reason) in [
            (Agent::Gemini, "gemini", R::UnsupportedAgent),
            (Agent::Cursor, "cursor", R::UnsupportedAgent),
            (Agent::Antigravity, "agy", R::AgentUnverified),
        ] {
            let mut f = fixture_with(1, agent, AgentState::Idle, "❯ ");
            assert_eq!(f.reasons(&[label]), vec![Some(reason)], "{label}");
            // Only requested agents are listed.
            assert!(f.reasons(&["claude"]).is_empty(), "{label}");
        }
        // Skipped panes cannot start a run and get no write.
        let mut f = fixture_with(1, Agent::Claude, AgentState::Working, "❯ ");
        assert_eq!(f.start(&[0]), Err(RestartStartError::NothingToRestart));
        assert!(f.app.agent_restart_report().is_none());
        f.assert_no_write(0).await;
    }

    #[tokio::test]
    async fn plan_caps_restartable_panes() {
        let mut f = fixture(RESTART_PANE_CAP + 1);
        let reasons = f.reasons(&[]);
        assert_eq!(reasons.len(), RESTART_PANE_CAP + 1);
        assert!(reasons[..RESTART_PANE_CAP].iter().all(Option::is_none));
        assert_eq!(reasons[RESTART_PANE_CAP], Some(AgentRestartReason::Cap));
        // Unknown labels are refused.
        let raw = f.app.handle_api_request(Request {
            id: "plan".into(),
            method: Method::AgentRestartPlan(AgentRestartPlanParams {
                agents: vec!["not-an-agent".into()],
            }),
        });
        assert!(raw.contains("invalid_request"), "{raw}");
    }

    #[tokio::test]
    async fn exit_timeout_sends_nothing_more() {
        let mut f = fixture(1);
        assert_eq!(f.start(&[0]), Ok(1));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        f.expect_exit(0, "/exit").await;
        assert!(!f.app.advance_agent_restart(now + RESTART_EXIT_TIMEOUT / 2));
        assert!(f.app.advance_agent_restart(now + RESTART_EXIT_TIMEOUT));
        let run = f.run();
        assert_eq!(run.panes[0].outcome, AgentRestartOutcome::Failed);
        assert_eq!(run.panes[0].reason, Some(AgentRestartReason::ExitTimeout));
        assert!(!run.active);
        f.assert_no_write(0).await;
    }

    #[tokio::test]
    async fn owner_input_cancels_one_pane_and_the_next_proceeds() {
        let mut f = fixture(2);
        assert_eq!(f.start(&[0, 1]), Ok(2));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        f.expect_exit(0, "/exit").await;
        // The owner types in pane 0 while it is exiting.
        let activity = std::sync::Arc::clone(
            f.app
                .lookup_runtime_sender(0, f.panes[0].pane_id)
                .unwrap()
                .supervisor_activity(),
        );
        activity.record_owner_input();
        assert!(f.app.advance_agent_restart(now));
        let run = f.run();
        assert_eq!(run.panes[0].outcome, AgentRestartOutcome::Skipped);
        assert_eq!(run.panes[0].reason, Some(AgentRestartReason::OwnerInput));
        // No stagger after a pane that was not relaunched: pane 1 already got its exit.
        assert_eq!(run.panes[1].outcome, AgentRestartOutcome::Exiting);
        f.expect_exit(1, "/exit").await;
        f.agent_exits(0);
        f.assert_no_write(0).await;
    }

    #[tokio::test]
    async fn restart_ends_the_pane_delegation() {
        let mut f = fixture(1);
        let pane = f.panes[0].pane_id;
        crate::supervisor::set_enabled_for_test(Some(true));
        let public = f.public(0);
        f.app
            .apply_supervisor_delegation(
                0,
                pane,
                &public,
                crate::supervisor::delegation::DelegationChoice::Hours2,
                crate::supervisor::now_ms(),
            )
            .unwrap();
        assert!(f.plan(&[]).panes[0].delegated);
        assert_eq!(f.start(&[0]), Ok(1));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        f.expect_exit(0, "/exit").await;
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(now));
        f.next_write(0).await;
        assert!(f
            .app
            .state
            .supervisor
            .delegations
            .active(pane, crate::supervisor::now_ms())
            .is_none());
    }

    #[test]
    fn no_api_method_starts_a_restart() {
        for method in ["agent.restart", "agents.restart", "agent.restart_run"] {
            let raw = serde_json::json!({"id": "x", "method": method, "params": {}});
            assert!(
                serde_json::from_value::<Request>(raw).is_err(),
                "{method} must not be an API method"
            );
        }
    }
}
