//! Fork: "restart agents" (0.3.5 spec 04). After an agent CLI update, the owner restarts
//! idle agent sessions in place: each pane gets the agent's documented exit command through
//! the supervised-write gates, then the agent's resume command for the session it reported.
//!
//! Security rules (spec R1-R3):
//! - The relaunch argv comes only from the agent's resume template and a session id that
//!   the running agent's integration reported and that passes `valid_resume_session_id`; a
//!   reported `resume_argv` is never read. The launch goes through the `agent.resume`
//!   launcher (`prepare_agent_start`).
//! - Blocked and working panes are never touched. The exit command goes through the same
//!   draft, fence and receipt gates as `agent.submit`, and an exit that has not reached its
//!   first byte is dropped when the pane leaves Idle, changes session or loses its agent.
//!   Nothing else is sent (no ctrl+c fallback). Owner input to a pane after the plan was
//!   issued cancels that pane for the rest of the run, with or without supervisor mode.
//!   A pane is exited only when its shell takes the prompt back afterwards.
//! - A run starts only from an attached Kelpie window (client control lane), and only over
//!   rows of a plan this server issued to that same connection: each row is bound to the
//!   pane, agent and session id the owner reviewed. The API offers the read-only plan. At
//!   most `RESTART_PANE_CAP` panes per run; a restarted pane's delegation ends as soon as
//!   its exit was written.
//!
//! Panes run one at a time, `[session] restart_stagger_ms` apart. The run is driven by the
//! server's scheduled-task tick through `advance_agent_restart`; nothing sleeps on the
//! server thread.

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
/// Default pause after each relaunch before the next pane (owner decision 7).
pub(crate) const DEFAULT_RESTART_STAGGER_MS: u32 = 1500;
/// Default time an agent has to leave after its exit command.
pub(crate) const DEFAULT_RESTART_EXIT_TIMEOUT_MS: u32 = 10_000;
/// Bounds applied to the configured timings.
const MAX_RESTART_STAGGER_MS: u32 = 60_000;
const MIN_RESTART_EXIT_TIMEOUT_MS: u32 = 1_000;
const MAX_RESTART_EXIT_TIMEOUT_MS: u32 = 120_000;
/// Agents planned when the request names none.
const DEFAULT_AGENTS: &[Agent] = &[Agent::Claude];
/// Most agent labels one request may name.
const MAX_REQUESTED_AGENTS: usize = 16;
/// How long an issued plan can be confirmed.
const PLAN_TTL: Duration = Duration::from_secs(10 * 60);
/// Most issued plans kept (one per client connection).
const MAX_ISSUED_PLANS: usize = 16;
/// How long after a run the resume evidence of its panes keeps being collected.
const EVIDENCE_WINDOW: Duration = Duration::from_secs(60);
/// After the exit timeout cancels an exit write still in flight, how long the run waits
/// for the writer's own outcome: its deadline (`SUBMIT_DEADLINE`, from acceptance) plus
/// room for the Enter of a text that was already committed.
const EXIT_WRITE_SETTLE: Duration =
    Duration::from_secs(crate::supervisor::submit::SUBMIT_DEADLINE.as_secs() + 5);

/// Active and last run of this server process, and the plans issued to attached
/// windows. Not persisted.
#[derive(Debug)]
pub(crate) struct AgentRestartState {
    run: Option<Run>,
    serial: u64,
    plans: Vec<IssuedPlan>,
    plan_serial: u64,
    /// Client connections shown the active or last run: the one that confirmed it and any
    /// window that opened the dialog while it ran.
    observers: Vec<u64>,
    stagger: Duration,
    exit_timeout: Duration,
    /// Resume evidence of the run's relaunched panes as last sent to its observers.
    reported_evidence: Vec<AgentRestartReason>,
    /// Test seam: parks each exit write (the debug submit hold) so a test can act
    /// before its first byte.
    #[cfg(test)]
    exit_hold: Option<Duration>,
}

impl Default for AgentRestartState {
    fn default() -> Self {
        Self::new(DEFAULT_RESTART_STAGGER_MS, DEFAULT_RESTART_EXIT_TIMEOUT_MS)
    }
}

impl AgentRestartState {
    /// Timings from `[session] restart_stagger_ms` and `restart_exit_timeout_ms`, bounded.
    pub(crate) fn new(stagger_ms: u32, exit_timeout_ms: u32) -> Self {
        Self {
            run: None,
            serial: 0,
            plans: Vec::new(),
            plan_serial: 0,
            observers: Vec::new(),
            reported_evidence: Vec::new(),
            stagger: Duration::from_millis(stagger_ms.min(MAX_RESTART_STAGGER_MS).into()),
            exit_timeout: Duration::from_millis(
                exit_timeout_ms
                    .clamp(MIN_RESTART_EXIT_TIMEOUT_MS, MAX_RESTART_EXIT_TIMEOUT_MS)
                    .into(),
            ),
            #[cfg(test)]
            exit_hold: None,
        }
    }

    /// Applies new timings; a step already waiting keeps its deadline.
    pub(crate) fn set_timings(&mut self, stagger_ms: u32, exit_timeout_ms: u32) {
        let fresh = Self::new(stagger_ms, exit_timeout_ms);
        self.stagger = fresh.stagger;
        self.exit_timeout = fresh.exit_timeout;
    }
}

/// A plan as issued to one client connection: the rows the owner can confirm.
#[derive(Debug)]
struct IssuedPlan {
    client_id: u64,
    plan_id: u64,
    issued_at: Instant,
    /// Wall clock at issue; owner input to a pane at or after it cancels that pane.
    issued_ms: u64,
    rows: Vec<PlannedRow>,
}

/// One restartable row of an issued plan, bound to what the owner reviewed.
#[derive(Debug, Clone)]
struct PlannedRow {
    pane: PaneId,
    public_pane_id: String,
    agent: Agent,
    session_id: String,
}

#[derive(Debug)]
struct Run {
    started_at_ms: u64,
    finished_at_ms: Option<u64>,
    finished_at: Option<Instant>,
    /// Owner input to a pane at or after this wall clock cancels that pane.
    plan_issued_ms: u64,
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
    /// The exit command was handed to the writer. `cancelled`: the exit timeout passed
    /// while the write was still in flight and its fence was tripped; the run now waits
    /// for the writer's outcome until `deadline`.
    Exiting {
        deadline: Instant,
        cancelled: bool,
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
    exit_submit_id: Option<String>,
    /// Receipt id held for the relaunch from before the exit until it is used.
    resume_reserved: Option<String>,
    resume_submit_id: Option<String>,
    /// The exit command reached the pane: the session it ended is gone.
    exit_written: bool,
    /// The agent's name before the exit; the relaunch keeps it.
    agent_name: Option<String>,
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
    /// No live plan issued to this connection under that id: the dialog must reload it.
    PlanStale,
}

impl RestartStartError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::AlreadyRunning => "restart_running",
            Self::NothingToRestart => "nothing_to_restart",
            Self::PlanStale => "plan_stale",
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

    /// The restart plan for `agents` with the current or last run. Read-only.
    pub(crate) fn agent_restart_plan(&mut self, agents: &[Agent]) -> AgentRestartPlan {
        let candidates = self.restart_candidates(agents);
        self.plan_from_candidates(&candidates)
    }

    /// The plan for `agents`, issued to the attached window `client_id`: its restartable
    /// rows are the only panes a run confirmed by that window may touch. Replaces the
    /// window's previous plan. A window that asks while a run is active also gets its
    /// progress.
    pub(crate) fn issue_agent_restart_plan(
        &mut self,
        client_id: u64,
        agents: &[Agent],
    ) -> (AgentRestartPlan, u64) {
        let candidates = self.restart_candidates(agents);
        let plan = self.plan_from_candidates(&candidates);
        let rows = candidates
            .into_iter()
            .filter(|candidate| candidate.skip.is_none())
            .filter_map(|candidate| {
                Some(PlannedRow {
                    pane: candidate.pane,
                    public_pane_id: candidate.public_pane_id,
                    agent: candidate.agent,
                    session_id: candidate.session_id?,
                })
            })
            .collect();
        let state = &mut self.agent_restart;
        state.plan_serial = state.plan_serial.wrapping_add(1);
        let plan_id = state.plan_serial;
        state.plans.retain(|issued| issued.client_id != client_id);
        if state.plans.len() >= MAX_ISSUED_PLANS {
            state.plans.remove(0);
        }
        state.plans.push(IssuedPlan {
            client_id,
            plan_id,
            issued_at: Instant::now(),
            issued_ms: crate::supervisor::now_ms(),
            rows,
        });
        if self.agent_restart_active() && !self.agent_restart.observers.contains(&client_id) {
            self.agent_restart.observers.push(client_id);
        }
        (plan, plan_id)
    }

    /// The run alone, for progress documents (no pane rows).
    pub(crate) fn agent_restart_progress(&self) -> AgentRestartPlan {
        AgentRestartPlan {
            pane_cap: RESTART_PANE_CAP as u32,
            panes: Vec::new(),
            run: self.agent_restart_report(),
        }
    }

    /// Client connections that should see run progress.
    pub(crate) fn agent_restart_observers(&self) -> Vec<u64> {
        self.agent_restart.observers.clone()
    }

    /// A client connection went away: its plan can no longer be confirmed.
    pub(crate) fn forget_agent_restart_client(&mut self, client_id: u64) {
        self.agent_restart
            .plans
            .retain(|issued| issued.client_id != client_id);
        self.agent_restart.observers.retain(|id| *id != client_id);
    }

    /// Applies `[session] restart_stagger_ms` and `restart_exit_timeout_ms`.
    pub(crate) fn set_agent_restart_timings(&mut self, stagger_ms: u32, exit_timeout_ms: u32) {
        self.agent_restart.set_timings(stagger_ms, exit_timeout_ms);
    }

    fn plan_from_candidates(&self, candidates: &[Candidate]) -> AgentRestartPlan {
        let panes = candidates
            .iter()
            .map(|candidate| {
                let workspace = self.state.workspaces.get(candidate.ws_idx);
                AgentRestartPlanPane {
                    pane_id: candidate.public_pane_id.clone(),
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
    /// The pane cap applies to the owner's selection, not here.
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
        panes
            .into_iter()
            .filter_map(|(ws_idx, pane_id)| self.restart_candidate(ws_idx, pane_id, agents))
            .collect()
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
        // R1: only a session ref from the agent's official integration source counts, and
        // only one the integration reported: a ref taken from a launch's own arguments
        // (`codex resume <id>`) stays unconfirmed until the running agent reports it.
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
                            && terminal.managed_agent_launch_session() != Some(session)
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
        } else if state != AgentState::Idle || launch_pending || terminal.sleep_phase.is_some() {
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
        if candidate.skip.is_none() && !self.restart_shell_returns(ws_idx, pane_id, agent) {
            candidate.skip = Some(AgentRestartReason::NoShell);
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

    /// The prompt box reads Clean by the agent's profile and no owner input is newer
    /// than the pane's last output. The sticky supervisor latch does not count: the
    /// owner's confirm in the restart dialog acts as a one-time handoff for each ticked
    /// pane (owner decision, 2026-12-05).
    fn restart_draft_clean(&self, ws_idx: usize, pane_id: PaneId, label: &str) -> bool {
        let Some(activity) = self
            .lookup_runtime_sender(ws_idx, pane_id)
            .map(|runtime| std::sync::Arc::clone(runtime.supervisor_activity()))
        else {
            return false;
        };
        self.pane_draft_state(
            ws_idx,
            pane_id,
            Some(label),
            false,
            activity.last_owner_input_ms(),
            activity.last_output_ms(),
        ) == DraftState::Clean
    }

    /// A surviving shell, or the existing shell-respawn contract after a sleep wake,
    /// must leave the pane ready for the relaunch when the identified agent exits.
    fn restart_shell_returns(&self, ws_idx: usize, pane_id: PaneId, agent: Agent) -> bool {
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return false;
        };
        let Some(child_pid) = runtime.child_pid() else {
            // Test runtimes have no process.
            return cfg!(test);
        };
        let Some(job) = crate::detect::foreground_job(child_pid) else {
            return false;
        };
        let Some((found, _, agent_pid)) = crate::detect::identify_agent_process_in_job(&job) else {
            return false;
        };
        found == agent && self.restart_has_shell_after_exit(pane_id, child_pid, agent_pid)
    }

    fn restart_has_shell_after_exit(
        &self,
        pane_id: PaneId,
        child_pid: u32,
        agent_pid: u32,
    ) -> bool {
        (child_pid == agent_pid
            && self.runtime_exit_action(pane_id) == super::RuntimeExitAction::RespawnShell)
            || crate::platform::pane_shell_outlives_agent(child_pid, agent_pid)
    }

    /// An explicit owner restart takes precedence over automatic sleep for only its
    /// queued/exiting panes. Stable pane IDs keep this true after a pane moves.
    pub(crate) fn agent_restart_reserves_terminal(
        &self,
        terminal_id: &crate::terminal::TerminalId,
    ) -> bool {
        self.agent_restart.run.as_ref().is_some_and(|run| {
            run.finished_at_ms.is_none()
                && run.entries.iter().any(|entry| {
                    matches!(
                        entry.outcome,
                        AgentRestartOutcome::Queued | AgentRestartOutcome::Exiting
                    ) && self
                        .find_pane(entry.pane)
                        .is_some_and(|(_, pane)| &pane.attached_terminal_id == terminal_id)
                })
        })
    }

    /// Owner input reached the pane at or after `since_ms` (stamped with or without
    /// supervisor mode).
    fn restart_owner_typed(&self, ws_idx: usize, pane_id: PaneId, since_ms: u64) -> bool {
        self.lookup_runtime_sender(ws_idx, pane_id)
            .map(|runtime| runtime.supervisor_activity())
            .is_some_and(|activity| {
                activity
                    .last_owner_input_ms()
                    .is_some_and(|input_ms| input_ms >= since_ms)
            })
    }

    /// True while a run is in progress.
    pub(crate) fn agent_restart_active(&self) -> bool {
        self.agent_restart
            .run
            .as_ref()
            .is_some_and(|run| run.finished_at_ms.is_none())
    }

    /// Keeps the supervisor registry fed while a run is active and, for a short while
    /// after it, while a relaunched pane's resume evidence is still pending.
    pub(crate) fn refresh_agent_restart_tracking(&mut self, now: Instant) {
        let tracking = self.agent_restart.run.as_ref().is_some_and(|run| {
            let Some(finished_at) = run.finished_at else {
                return true;
            };
            now.saturating_duration_since(finished_at) < EVIDENCE_WINDOW
                && run.entries.iter().any(|entry| {
                    entry.outcome == AgentRestartOutcome::Restarted
                        && self.restart_evidence(entry) == AgentRestartReason::Pending
                })
        });
        self.state.restart_tracking = tracking;
    }

    /// Starts a run over the panes of `pane_ids` that are restartable rows of the plan
    /// `plan_id` issued to `client_id`. Reached only from the owner's confirm in that
    /// attached window. Each pane must still host the agent and session of its row; owner
    /// input to it since the plan was issued skips it. Returns the number of panes queued.
    pub(crate) fn start_agent_restart(
        &mut self,
        client_id: u64,
        plan_id: u64,
        pane_ids: &[String],
    ) -> Result<usize, RestartStartError> {
        if self.agent_restart_active() {
            return Err(RestartStartError::AlreadyRunning);
        }
        let Some(position) = self.agent_restart.plans.iter().position(|issued| {
            issued.client_id == client_id
                && issued.plan_id == plan_id
                && issued.issued_at.elapsed() < PLAN_TTL
        }) else {
            return Err(RestartStartError::PlanStale);
        };
        // One confirm per plan.
        let issued = self.agent_restart.plans.remove(position);
        let agents: Vec<Agent> = issued.rows.iter().fold(Vec::new(), |mut agents, row| {
            if !agents.contains(&row.agent) {
                agents.push(row.agent);
            }
            agents
        });
        let candidates = self.restart_candidates(&agents);
        let mut entries: Vec<RunEntry> = Vec::new();
        let mut selected = 0usize;
        for pane_id in pane_ids {
            // Only rows the owner was shown as restartable count.
            let Some(row) = issued
                .rows
                .iter()
                .find(|row| &row.public_pane_id == pane_id)
            else {
                continue;
            };
            if entries.iter().any(|entry| entry.pane == row.pane) {
                continue;
            }
            selected += 1;
            if selected > RESTART_PANE_CAP {
                entries.push(RunEntry::skipped(row, AgentRestartReason::Cap));
                continue;
            }
            let candidate = candidates
                .iter()
                .find(|candidate| candidate.pane == row.pane);
            let skip = match candidate {
                None => Some(AgentRestartReason::PaneGone),
                Some(candidate) if candidate.skip.is_some() => candidate.skip,
                Some(candidate)
                    if candidate.agent != row.agent
                        || candidate.session_id.as_deref() != Some(row.session_id.as_str()) =>
                {
                    Some(AgentRestartReason::SessionChanged)
                }
                Some(candidate)
                    if self.restart_owner_typed(
                        candidate.ws_idx,
                        candidate.pane,
                        issued.issued_ms,
                    ) =>
                {
                    Some(AgentRestartReason::OwnerInput)
                }
                Some(_) => None,
            };
            entries.push(match skip {
                Some(reason) => RunEntry::skipped(row, reason),
                None => RunEntry::queued(row),
            });
        }
        // Keep plan order, so panes restart in workspace order.
        entries.sort_by_key(|entry| {
            issued
                .rows
                .iter()
                .position(|row| row.pane == entry.pane)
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
        self.agent_restart.observers = vec![client_id];
        self.agent_restart.reported_evidence.clear();
        self.agent_restart.run = Some(Run {
            started_at_ms: crate::supervisor::now_ms(),
            finished_at_ms: None,
            finished_at: None,
            plan_issued_ms: issued.issued_ms,
            entries,
            cursor: 0,
            step: Step::Idle,
            next_at: Instant::now(),
            serial: self.agent_restart.serial,
        });
        self.state.restart_tracking = true;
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
        for _ in 0..=RESTART_PANE_CAP * 2 + 1 {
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
                        self.finish_agent_restart(now);
                        return true;
                    }
                    self.restart_begin_entry(now);
                    changed = true;
                }
            }
        }
        changed
    }

    fn finish_agent_restart(&mut self, now: Instant) {
        let Some(run) = self.agent_restart.run.as_mut() else {
            return;
        };
        run.finished_at_ms = Some(crate::supervisor::now_ms());
        run.finished_at = Some(now);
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
        self.refresh_agent_restart_tracking(now);
    }

    /// Starts the entry at the cursor: re-checks it, reserves its receipts, then sends
    /// the exit command.
    fn restart_begin_entry(&mut self, now: Instant) {
        let Some((index, pane, agent, serial, plan_issued_ms)) =
            self.agent_restart.run.as_ref().map(|run| {
                let entry = &run.entries[run.cursor];
                (
                    run.cursor,
                    entry.pane,
                    entry.agent,
                    run.serial,
                    run.plan_issued_ms,
                )
            })
        else {
            return;
        };
        if self.restart_entry(index).outcome != AgentRestartOutcome::Queued {
            // Skipped at confirm time; already final.
            self.restart_advance_cursor(now, false);
            return;
        }
        // Re-check: the pane may have changed since the owner confirmed.
        let ws_idx = self.find_pane(pane).map(|(ws_idx, _)| ws_idx);
        let candidate = ws_idx.and_then(|ws_idx| self.restart_candidate(ws_idx, pane, &[agent]));
        let skip = match candidate.as_ref() {
            None => Some(AgentRestartReason::PaneGone),
            Some(candidate) if candidate.skip.is_some() => candidate.skip,
            // Bound to the reviewed session: a different conversation is not restarted.
            Some(candidate)
                if candidate.session_id.as_deref()
                    != Some(self.restart_entry(index).session_id.as_str()) =>
            {
                Some(AgentRestartReason::SessionChanged)
            }
            Some(candidate) if self.restart_owner_typed(candidate.ws_idx, pane, plan_issued_ms) => {
                Some(AgentRestartReason::OwnerInput)
            }
            Some(_) => None,
        };
        let (Some(candidate), None) = (candidate, skip) else {
            let reason = skip.unwrap_or(AgentRestartReason::PaneGone);
            self.restart_settle(
                index,
                AgentRestartOutcome::Skipped,
                Some(reason),
                None,
                now,
                false,
            );
            return;
        };
        let exit_submit_id = format!("restart-{serial}-{index}-exit");
        let resume_submit_id = format!("restart-{serial}-{index}-resume");
        // Room and ids for both receipts before anything is sent, so an exited agent
        // always gets its relaunch receipt.
        if !self
            .state
            .supervisor
            .submits
            .reserve(&[&exit_submit_id, &resume_submit_id])
        {
            self.restart_settle(
                index,
                AgentRestartOutcome::Failed,
                Some(AgentRestartReason::ExitRejected),
                Some("submit_capacity".to_string()),
                now,
                false,
            );
            return;
        }
        let agent_name = self
            .state
            .workspaces
            .get(candidate.ws_idx)
            .and_then(|ws| ws.pane_state(pane))
            .and_then(|pane| self.state.terminals.get(&pane.attached_terminal_id))
            .and_then(|terminal| terminal.agent_name.clone());
        {
            let entry = self.restart_entry_mut(index);
            entry.public_pane_id = candidate.public_pane_id.clone();
            entry.exit_submit_id = Some(exit_submit_id.clone());
            entry.resume_reserved = Some(resume_submit_id);
            entry.agent_name = agent_name;
        }
        let target_ref = self
            .state
            .supervisor
            .target_ref(pane, &candidate.public_pane_id);
        #[cfg(test)]
        let hold = self.agent_restart.exit_hold;
        #[cfg(not(test))]
        let hold = None;
        match self.submit_restart_exit(target_ref, exit_submit_id.clone(), hold) {
            Ok(_) => {
                self.restart_entry_mut(index).outcome = AgentRestartOutcome::Exiting;
                let exit_timeout = self.agent_restart.exit_timeout;
                if let Some(run) = self.agent_restart.run.as_mut() {
                    run.step = Step::Exiting {
                        deadline: now + exit_timeout,
                        cancelled: false,
                    };
                }
            }
            Err(code) => {
                self.state
                    .supervisor
                    .submits
                    .release_reservation(&exit_submit_id);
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
        let Some((index, deadline, cancelled, plan_issued_ms)) = self
            .agent_restart
            .run
            .as_ref()
            .and_then(|run| match &run.step {
                Step::Exiting {
                    deadline,
                    cancelled,
                } => Some((run.cursor, *deadline, *cancelled, run.plan_issued_ms)),
                Step::Idle => None,
            })
        else {
            return false;
        };
        let (pane, agent, exit_submit_id) = {
            let entry = self.restart_entry(index);
            (
                entry.pane,
                entry.agent,
                entry.exit_submit_id.clone().unwrap_or_default(),
            )
        };
        let receipt = self.state.supervisor.submits.get(&exit_submit_id).cloned();
        let state = receipt.as_ref().map(|receipt| receipt.state);
        let reason = receipt.as_ref().and_then(|receipt| receipt.reason);
        match (state, reason) {
            // The exit text and Enter are still being written: never relaunch over them.
            (Some(SubmitState::Accepted), _) => {
                if now < deadline {
                    return false;
                }
                if !cancelled {
                    // Timed out with the write in flight: drop it if its first byte has
                    // not gone out, and follow a committed one to its outcome, so an exit
                    // can never land after this pane was given up.
                    self.state.supervisor.submits.trip_pane_exits(
                        pane,
                        crate::supervisor::fence::FenceReason::GenerationChanged,
                    );
                    if let Some(run) = self.agent_restart.run.as_mut() {
                        run.step = Step::Exiting {
                            deadline: now + EXIT_WRITE_SETTLE,
                            cancelled: true,
                        };
                    }
                    return false;
                }
                // The writer did not report back in time. The exit may still land, so
                // the session's delegation ends as for a written exit.
                self.restart_exit_written(index);
                self.restart_settle(
                    index,
                    AgentRestartOutcome::Failed,
                    Some(AgentRestartReason::ExitTimeout),
                    Some("exit_write_unsettled".to_string()),
                    now,
                    false,
                );
                return true;
            }
            // The exit timeout cancelled the write before its first byte: nothing reached
            // the pane.
            (Some(SubmitState::Fenced), _) if cancelled => {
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
            // Written. A generation change while the Enter was being written is the
            // targeted agent leaving (its exit report) or a change the checks below see:
            // the bytes reached the pane either way.
            (Some(SubmitState::Written), _)
            | (
                Some(SubmitState::Indeterminate),
                Some(SubmitReason::GenerationChangedDuringWrite),
            ) => self.restart_exit_written(index),
            // The owner typed after the exit text was committed: its Enter was still
            // written, so the session may end. Its delegation ends with it; nothing more
            // is sent.
            (Some(SubmitState::Indeterminate), Some(SubmitReason::OwnerInputDuringWrite)) => {
                self.restart_exit_written(index);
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
            // The pane closed while the exit was being written.
            (Some(SubmitState::Indeterminate), Some(SubmitReason::PaneClosedDuringWrite)) => {
                self.restart_exit_written(index);
                self.restart_settle(
                    index,
                    AgentRestartOutcome::Failed,
                    Some(AgentRestartReason::PaneGone),
                    None,
                    now,
                    false,
                );
                return true;
            }
            (Some(SubmitState::Fenced), Some(SubmitReason::OwnerInput)) => {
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
            // Dropped before its first byte: the pane left Idle, changed session or lost
            // its agent. Nothing was written.
            (Some(SubmitState::Fenced), Some(SubmitReason::GenerationChanged)) => {
                let reason = self
                    .find_pane(pane)
                    .map(|(ws_idx, _)| ws_idx)
                    .and_then(|ws_idx| self.restart_candidate(ws_idx, pane, &[agent]))
                    .and_then(|candidate| candidate.skip)
                    .unwrap_or(AgentRestartReason::SessionChanged);
                self.restart_settle(
                    index,
                    AgentRestartOutcome::Skipped,
                    Some(reason),
                    None,
                    now,
                    false,
                );
                return true;
            }
            (other, _) => {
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
        let agent_in_front = crate::app::agents::live_runtime_agent(runtime) == Some(agent);
        // Owner typing in the pane cancels its step; nothing more is sent: text typed at
        // the shell must never be extended by the resume command.
        if self.restart_owner_typed(ws_idx, pane, plan_issued_ms) {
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

    /// The exit reached the pane: the session it ends takes its delegation with it (R3),
    /// whether or not the relaunch follows.
    fn restart_exit_written(&mut self, index: usize) {
        let entry = self.restart_entry_mut(index);
        if entry.exit_written {
            return;
        }
        entry.exit_written = true;
        let pane = entry.pane;
        if self.state.supervisor.delegations.revoke(pane) {
            self.state.mark_session_dirty();
        }
    }

    /// The agent left: launch its resume command at the pane's current address.
    fn restart_relaunch(&mut self, index: usize, ws_idx: usize, now: Instant) {
        let (pane, agent, session_id, agent_name, submit_id) = {
            let entry = self.restart_entry(index);
            (
                entry.pane,
                entry.agent,
                entry.session_id.clone(),
                entry.agent_name.clone(),
                entry.resume_reserved.clone().unwrap_or_default(),
            )
        };
        // The pane may have moved since the exit; its public id follows it.
        let Some(public_pane_id) = self.public_pane_id(ws_idx, pane) else {
            self.restart_settle(
                index,
                AgentRestartOutcome::Failed,
                Some(AgentRestartReason::PaneGone),
                None,
                now,
                false,
            );
            return;
        };
        self.restart_entry_mut(index).public_pane_id = public_pane_id.clone();
        // Keep the owner's name for the agent when it is still free.
        let name = agent_name.filter(|name| {
            crate::app::agents::valid_agent_name(name)
                && self.agent_name_conflicts(name, "").is_empty()
        });
        let launch = ResumeLaunch {
            submit_id: submit_id.clone(),
            public_pane_id,
            session_id,
            agent,
            name,
            allow_handoff: false,
            owner_confirmed: true,
        };
        match self.launch_resume(ws_idx, pane, &launch) {
            Ok(receipt) => {
                {
                    let entry = self.restart_entry_mut(index);
                    entry.resume_submit_id = Some(submit_id);
                    entry.resume_reserved = None;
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

    /// Records the entry's final outcome, gives back an unused receipt reservation, logs
    /// one bounded line and moves to the next entry (after the stagger when a relaunch
    /// was sent).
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
        let unused = entry.resume_reserved.take();
        // Telemetry: agent label and fixed codes only, never ids or text.
        tracing::info!(
            event = "agent.restart.pane",
            subsystem = "supervisor",
            agent = crate::detect::agent_label(entry.agent),
            outcome = outcome.as_str(),
            reason = reason.map_or("none", AgentRestartReason::as_str),
        );
        if let Some(submit_id) = unused {
            self.state
                .supervisor
                .submits
                .release_reservation(&submit_id);
        }
        self.restart_advance_cursor(now, launched);
    }

    fn restart_advance_cursor(&mut self, now: Instant, launched: bool) {
        let stagger = self.agent_restart.stagger;
        if let Some(run) = self.agent_restart.run.as_mut() {
            run.cursor += 1;
            run.step = Step::Idle;
            run.next_at = if launched { now + stagger } else { now };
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

    /// True once each time the resume evidence of the run's relaunched panes changed
    /// since it was last taken, while the run is active or its evidence window is open.
    /// The windows watching the run are told then, so a session the last agent reports
    /// after the run finished still reaches an open dialog.
    pub(crate) fn take_agent_restart_evidence_change(&mut self, now: Instant) -> bool {
        let Some(run) = self.agent_restart.run.as_ref() else {
            return false;
        };
        if run
            .finished_at
            .is_some_and(|finished| now.saturating_duration_since(finished) >= EVIDENCE_WINDOW)
        {
            return false;
        }
        let current = || {
            run.entries
                .iter()
                .filter(|entry| entry.outcome == AgentRestartOutcome::Restarted)
                .map(|entry| self.restart_evidence(entry))
        };
        if current().eq(self.agent_restart.reported_evidence.iter().copied()) {
            return false;
        }
        let evidence = current().collect();
        self.agent_restart.reported_evidence = evidence;
        true
    }

    /// The active or last run, with the resume evidence of restarted panes.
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
                    exit_submit_id: entry.exit_submit_id.clone(),
                    resume_submit_id: entry.resume_submit_id.clone(),
                })
                .collect(),
        })
    }

    /// Resume evidence from the relaunch's `resume` receipt, settled once by the same
    /// rules as `agent.resume` (the first session the relaunched agent reports, with a
    /// `startup` or `resume` start source for a match).
    fn restart_evidence(&self, entry: &RunEntry) -> AgentRestartReason {
        match entry
            .resume_submit_id
            .as_deref()
            .and_then(|id| self.state.supervisor.submits.get(id))
            .and_then(|receipt| receipt.resume)
        {
            Some(ResumeEvidence::Verified) => AgentRestartReason::Verified,
            Some(ResumeEvidence::Mismatch) => AgentRestartReason::Mismatch,
            _ => AgentRestartReason::Pending,
        }
    }
}

impl RunEntry {
    fn queued(row: &PlannedRow) -> Self {
        Self {
            pane: row.pane,
            public_pane_id: row.public_pane_id.clone(),
            agent: row.agent,
            session_id: row.session_id.clone(),
            outcome: AgentRestartOutcome::Queued,
            reason: None,
            error_code: None,
            exit_submit_id: None,
            resume_reserved: None,
            resume_submit_id: None,
            exit_written: false,
            agent_name: None,
        }
    }

    fn skipped(row: &PlannedRow, reason: AgentRestartReason) -> Self {
        Self {
            outcome: AgentRestartOutcome::Skipped,
            reason: Some(reason),
            ..Self::queued(row)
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
    const CLIENT: u64 = 7;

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
            let pane = self.panes[index].pane_id;
            let (ws_idx, _) = self.app.find_pane(pane).unwrap();
            self.app.public_pane_id(ws_idx, pane).unwrap()
        }

        fn terminal(&mut self, index: usize) -> &mut crate::terminal::TerminalState {
            let id = self.panes[index].terminal_id.clone();
            self.app.state.terminals.get_mut(&id).unwrap()
        }

        fn activity(
            &self,
            index: usize,
        ) -> std::sync::Arc<crate::supervisor::activity::PaneActivity> {
            let id = &self.panes[index].terminal_id;
            std::sync::Arc::clone(
                self.app
                    .terminal_runtimes
                    .get(id)
                    .unwrap()
                    .supervisor_activity(),
            )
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

        /// The plan the attached window `CLIENT` is shown.
        fn issue(&mut self, agents: &[Agent]) -> u64 {
            self.app.issue_agent_restart_plan(CLIENT, agents).1
        }

        /// The owner reviews the Claude plan and confirms `panes`.
        fn start(&mut self, panes: &[usize]) -> Result<usize, RestartStartError> {
            let plan_id = self.issue(&[Agent::Claude]);
            let ids = panes.iter().map(|i| self.public(*i)).collect::<Vec<_>>();
            self.app.start_agent_restart(CLIENT, plan_id, &ids)
        }

        /// The agent left the pane (process exit observed by detection).
        fn agent_exits(&mut self, index: usize) {
            let terminal = self.terminal(index);
            terminal.hook_authority = None;
            terminal.set_detected_state(None, AgentState::Unknown);
            terminal.clear_agent_name();
        }

        fn exit_bytes(&self, index: usize, text: &str) -> (Bytes, Bytes) {
            let runtime = self
                .app
                .terminal_runtimes
                .get(&self.panes[index].terminal_id)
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
                .terminal_runtimes
                .get(&self.panes[index].terminal_id)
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

        /// The agent's integration reports a session, the way hooks do.
        fn report_session(&mut self, index: usize, value: &str, start_source: &str, seq: u64) {
            let pane_id = self.panes[index].pane_id;
            self.app
                .handle_internal_event(AppEvent::AgentSessionReported {
                    pane_id,
                    source: "kelpie:claude".into(),
                    agent_label: "claude".into(),
                    seq: Some(seq),
                    session_ref: AgentSessionRef::id(value),
                    session_start_source: Some(start_source.into()),
                });
        }

        fn run(&self) -> AgentRestartRunReport {
            self.app.agent_restart_report().expect("a run")
        }
    }

    #[tokio::test]
    async fn restart_keeps_a_woken_direct_agent_pane_and_resumes_its_session() {
        let mut f = fixture(1);
        let pane_id = f.panes[0].pane_id;
        let terminal_id = f.panes[0].terminal_id.clone();
        let pid = std::process::id();
        assert!(!f.app.restart_has_shell_after_exit(pane_id, pid, pid));
        f.terminal(0).respawn_shell_on_exit = true;
        f.terminal(0).sleep_generation = 41;
        assert!(f.app.restart_has_shell_after_exit(pane_id, pid, pid));
        assert!(!f.app.restart_has_shell_after_exit(pane_id, pid, u32::MAX));
        assert_eq!(f.start(&[0]), Ok(1));
        assert!(f.app.advance_agent_restart(Instant::now()));
        f.expect_exit(0, "/exit").await;

        // The same tagged exit emitted by a resumed native runtime must keep the
        // pane and replace the direct CLI with the ordinary shell.
        f.app.state.default_shell = super::super::test_support::exiting_test_command().into();
        f.app.handle_internal_event(AppEvent::AgentSleepRuntime {
            terminal_id: terminal_id.clone(),
            generation: 41,
            event: Box::new(AppEvent::PaneDied {
                pane_id,
                exit_reason: crate::platform::ChildExitReason::Exited,
            }),
        });
        assert!(f.app.find_pane(pane_id).is_some());
        assert!(!f.terminal(0).respawn_shell_on_exit);
        let shell = f.app.terminal_runtimes.remove(&terminal_id).unwrap();
        assert!(shell.child_pid().is_some());
        shell.shutdown();
        // Observe relaunch bytes on a replacement shell channel, without starting
        // a native agent in the unit suite.
        let (runtime, rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        f.app.terminal_runtimes.insert(terminal_id, runtime);
        f.panes[0].rx = rx;
        assert!(f.app.advance_agent_restart(Instant::now()));
        assert_eq!(
            f.next_write(0).await,
            f.start_bytes(0, &["claude", "--resume", "sess-0"])
        );
        assert_eq!(f.run().panes[0].outcome, AgentRestartOutcome::Restarted);
    }

    #[tokio::test]
    async fn restart_reserves_only_its_queued_and_exiting_terminals_from_sleep() {
        let mut f = fixture(3);
        assert_eq!(f.start(&[0, 1]), Ok(2));
        let reserved = |f: &Fx, index: usize| {
            f.app
                .agent_restart_reserves_terminal(&f.panes[index].terminal_id)
        };
        assert!(reserved(&f, 0));
        assert!(reserved(&f, 1));
        assert!(!reserved(&f, 2));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        assert!(reserved(&f, 0));
        f.expect_exit(0, "/exit").await;
        assert!(reserved(&f, 0));
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(now));
        assert!(!reserved(&f, 0));
        assert!(reserved(&f, 1));
        // A move changes the address, but the pending reservation follows the pane.
        f.app.state.workspaces.swap(1, 2);
        assert!(reserved(&f, 1));
        f.terminal(1)
            .set_detected_state(Some(Agent::Claude), AgentState::Working);
        assert!(f.app.advance_agent_restart(now + Duration::from_secs(2)));
        assert!(!reserved(&f, 1));
    }

    #[tokio::test]
    async fn restart_waits_for_sleep_identity_checks_and_wakes_to_finish() {
        let mut f = fixture(1);
        for phase in [
            crate::agent_sleep::SleepPhase::Asleep,
            crate::agent_sleep::SleepPhase::Checking {
                generation: 1,
                root: (1, 1),
                frontend: (2, 2),
                input_at_start: None,
                started_at_ms: 0,
                deadline: Instant::now() + Duration::from_secs(30),
                session: None,
                cancelled: false,
                next_check_at: Instant::now(),
            },
            crate::agent_sleep::SleepPhase::Waking {
                generation: 1,
                verified: false,
                ready: false,
                started_at_ms: 0,
                deadline: Instant::now() + Duration::from_secs(30),
            },
        ] {
            f.terminal(0).sleep_phase = Some(phase);
            assert_eq!(
                f.reasons(&["claude"]),
                vec![Some(AgentRestartReason::NotReady)]
            );
        }
        f.terminal(0).sleep_phase = None;
        assert_eq!(f.reasons(&["claude"]), vec![None]);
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
        // The owner named the agent; the relaunch keeps the name.
        terminal.agent_name = Some("reviewer".into());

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
        assert_eq!(
            run.panes[0].exit_submit_id.as_deref(),
            Some("restart-1-0-exit")
        );
        assert_eq!(f.terminal(0).agent_name.as_deref(), Some("reviewer"));
        // Waits for the stagger before finishing.
        assert!(run.active);
        assert!(!f.app.advance_agent_restart(now));
        assert!(f
            .app
            .advance_agent_restart(now + Duration::from_millis(1500)));
        assert!(!f.app.agent_restart_active());
        f.assert_no_write(0).await;

        // A state report naming the session is not resume evidence (M5): only the
        // relaunched agent's session report with a resume start source verifies.
        f.terminal(0).hook_authority = Some(crate::terminal::state::HookAuthority {
            source: "kelpie:claude".into(),
            agent_label: "claude".into(),
            state: AgentState::Idle,
            message: None,
            reported_at: Instant::now() + Duration::from_millis(1),
            session_ref: AgentSessionRef::id("sess-0"),
        });
        assert_eq!(f.run().panes[0].reason, Some(AgentRestartReason::Pending));
        let after = Instant::now();
        assert!(
            f.app.take_agent_restart_evidence_change(after),
            "the relaunch itself"
        );
        assert!(!f.app.take_agent_restart_evidence_change(after));
        f.report_session(0, "sess-0", "resume", 50);
        assert_eq!(f.run().panes[0].reason, Some(AgentRestartReason::Verified));
        // MEDIUM 3: the run has finished; the verdict still reaches watching windows.
        assert!(f.app.take_agent_restart_evidence_change(after));
        assert!(!f.app.take_agent_restart_evidence_change(after));
        // Settled once: a later report does not change it.
        f.report_session(0, "other", "startup", 51);
        assert_eq!(f.run().panes[0].reason, Some(AgentRestartReason::Verified));
        // Both receipts are readable with supervisor mode off (L1).
        for id in ["restart-1-0-exit", "restart-1-0-resume"] {
            let raw = f.app.handle_api_request(Request {
                id: "status".into(),
                method: Method::AgentSubmitStatus(
                    crate::api::schema::supervisor::AgentSubmitStatusParams {
                        submit_id: id.into(),
                    },
                ),
            });
            assert!(raw.contains("\"receipt\""), "{raw}");
        }
    }

    #[tokio::test]
    async fn codex_exits_with_quit() {
        let mut f = fixture_with(1, Agent::Codex, AgentState::Idle, "");
        // Codex reads Clean from its own composer row.
        let (runtime, rx) = crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
            80,
            24,
            0,
            "Done.\r\n\r\n\u{203a} \x1b[2mAsk Codex to do anything\x1b[0m\r\n\r\n  100% context left"
                .as_bytes(),
            8,
        );
        runtime.supervisor_activity().set_stamps_for_test(100, 0);
        let terminal_id = f.panes[0].terminal_id.clone();
        f.app.terminal_runtimes.insert(terminal_id, runtime);
        f.panes[0].rx = rx;
        assert_eq!(f.reasons(&["codex"]), vec![None]);
        let plan_id = f.issue(&[Agent::Codex]);
        let ids = vec![f.public(0)];
        assert_eq!(f.app.start_agent_restart(CLIENT, plan_id, &ids), Ok(1));
        assert!(f.app.advance_agent_restart(Instant::now()));
        f.expect_exit(0, "/quit").await;
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(Instant::now()));
        assert_eq!(
            f.next_write(0).await,
            f.start_bytes(0, &["codex", "resume", "sess-0"])
        );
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
        f.activity(0).set_stamps_for_test(100, 200);
        assert_eq!(f.reasons(&[]), vec![Some(R::DraftNotClean)]);
        // Owner latch set (supervisor mode on) with output since and a clean box: the
        // owner's confirm is the handoff, so the pane is restartable.
        let mut f = fixture(1);
        crate::supervisor::set_enabled_for_test(Some(true));
        let activity = f.activity(0);
        activity.record_owner_input();
        activity.set_stamps_for_test(200, 100);
        assert!(activity.draft_latched());
        assert_eq!(f.reasons(&[]), vec![None]);
        // ...but owner input newer than the output still is not.
        activity.set_stamps_for_test(100, 200);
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
        // H5: a session named only by the launch's own arguments (`codex resume <id>`)
        // is not one the running agent reported.
        let mut f = fixture_with(1, Agent::Codex, AgentState::Idle, "");
        let launched = session("kelpie:codex", "codex", "from-args");
        f.terminal(0)
            .set_managed_agent_launch_session(launched.clone());
        assert_eq!(f.reasons(&["codex"]), vec![Some(R::NoSession)]);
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
        // Skipped panes are not rows of the plan: nothing to start and no write.
        let mut f = fixture_with(1, Agent::Claude, AgentState::Working, "❯ ");
        assert_eq!(f.start(&[0]), Err(RestartStartError::NothingToRestart));
        assert!(f.app.agent_restart_report().is_none());
        f.assert_no_write(0).await;
    }

    #[tokio::test]
    async fn the_cap_applies_to_the_owner_selection_not_the_plan() {
        // M6: 33 restartable panes are all offered; a run takes at most 32 of them.
        let mut f = fixture(RESTART_PANE_CAP + 1);
        let reasons = f.reasons(&[]);
        assert_eq!(reasons.len(), RESTART_PANE_CAP + 1);
        assert!(reasons.iter().all(Option::is_none));
        let plan_id = f.issue(&[Agent::Claude]);
        let ids = (0..=RESTART_PANE_CAP)
            .map(|i| f.public(i))
            .collect::<Vec<_>>();
        assert_eq!(
            f.app.start_agent_restart(CLIENT, plan_id, &ids),
            Ok(RESTART_PANE_CAP)
        );
        let run = f.run();
        assert_eq!(run.panes.len(), RESTART_PANE_CAP + 1);
        assert_eq!(
            run.panes[RESTART_PANE_CAP].reason,
            Some(AgentRestartReason::Cap)
        );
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
    async fn a_run_needs_a_plan_issued_to_the_same_window() {
        // H1: the run is bound to a plan this server issued to the confirming connection.
        let mut f = fixture(2);
        let ids = vec![f.public(0)];
        assert_eq!(
            f.app.start_agent_restart(CLIENT, 1, &ids),
            Err(RestartStartError::PlanStale),
            "no plan was issued"
        );
        let plan_id = f.issue(&[Agent::Claude]);
        assert_eq!(
            f.app.start_agent_restart(CLIENT + 1, plan_id, &ids),
            Err(RestartStartError::PlanStale),
            "another connection's plan"
        );
        // A pane that was not a restartable row of the plan is ignored.
        f.terminal(1)
            .set_detected_state(Some(Agent::Claude), AgentState::Working);
        let plan_id = f.issue(&[Agent::Claude]);
        f.terminal(1)
            .set_detected_state(Some(Agent::Claude), AgentState::Idle);
        let both = vec![f.public(0), f.public(1)];
        assert_eq!(f.app.start_agent_restart(CLIENT, plan_id, &both), Ok(1));
        assert_eq!(f.run().panes.len(), 1);
        // A plan confirms one run only.
        f.app.advance_agent_restart(Instant::now());
        f.expect_exit(0, "/exit").await;
        f.app.agent_restart.run = None;
        assert_eq!(
            f.app.start_agent_restart(CLIENT, plan_id, &both),
            Err(RestartStartError::PlanStale)
        );
        // A window that went away takes its plan with it.
        let plan_id = f.issue(&[Agent::Claude]);
        f.app.forget_agent_restart_client(CLIENT);
        assert_eq!(
            f.app.start_agent_restart(CLIENT, plan_id, &both),
            Err(RestartStartError::PlanStale)
        );
        f.assert_no_write(1).await;
    }

    #[tokio::test]
    async fn rows_are_bound_to_the_reviewed_agent_and_session() {
        use AgentRestartReason as R;
        // H4: a different session in the pane after the owner's review is skipped, at
        // confirm and when the pane's turn comes.
        let mut f = fixture(2);
        let plan_id = f.issue(&[Agent::Claude]);
        f.terminal(0).persisted_agent_session =
            Some(session("kelpie:claude", "claude", "replaced"));
        let ids = vec![f.public(0), f.public(1)];
        assert_eq!(f.app.start_agent_restart(CLIENT, plan_id, &ids), Ok(1));
        assert_eq!(f.run().panes[0].reason, Some(R::SessionChanged));
        let now = Instant::now();
        // Pane 1 switches conversation while pane 0 is being decided.
        f.terminal(1).persisted_agent_session =
            Some(session("kelpie:claude", "claude", "switched"));
        assert!(f.app.advance_agent_restart(now));
        let run = f.run();
        assert_eq!(run.panes[1].outcome, AgentRestartOutcome::Skipped);
        assert_eq!(run.panes[1].reason, Some(R::SessionChanged));
        assert!(!run.active);
        f.assert_no_write(0).await;
        f.assert_no_write(1).await;
    }

    #[tokio::test]
    async fn owner_input_since_the_plan_cancels_without_supervisor_mode() {
        // H2: the owner typed after reviewing the plan; a later repaint makes the prompt
        // look clean again, but the pane is still skipped (sticky for the run).
        let mut f = fixture(2);
        let plan_id = f.issue(&[Agent::Claude]);
        let later = crate::supervisor::now_ms() + 5;
        f.activity(0).set_stamps_for_test(later + 10, later);
        let ids = vec![f.public(0), f.public(1)];
        assert_eq!(f.app.start_agent_restart(CLIENT, plan_id, &ids), Ok(1));
        assert_eq!(
            f.run().panes[0].reason,
            Some(AgentRestartReason::OwnerInput)
        );
        // Pane 1: owner input after the confirm, repainted, before its turn.
        f.activity(1).set_stamps_for_test(later + 10, later);
        assert!(f.app.advance_agent_restart(Instant::now()));
        assert_eq!(
            f.run().panes[1].reason,
            Some(AgentRestartReason::OwnerInput)
        );
        f.assert_no_write(0).await;
        f.assert_no_write(1).await;
    }

    #[tokio::test]
    async fn a_queued_exit_is_dropped_when_the_agent_leaves_or_starts_working() {
        // H2 (generation fence with supervisor mode off) and H3 (pane left Idle): the
        // exit was accepted, but the writer has not reached its first byte yet.
        for (agent, state, process_exited, reason) in [
            (
                None,
                AgentState::Unknown,
                true,
                AgentRestartReason::SessionChanged,
            ),
            (
                Some(Agent::Claude),
                AgentState::Working,
                false,
                AgentRestartReason::Working,
            ),
        ] {
            let mut f = fixture(1);
            f.app.agent_restart.exit_hold = Some(Duration::from_millis(200));
            assert_eq!(f.start(&[0]), Ok(1));
            assert!(f.app.advance_agent_restart(Instant::now()));
            assert_eq!(f.run().panes[0].outcome, AgentRestartOutcome::Exiting);
            let pane_id = f.panes[0].pane_id;
            f.app.handle_internal_event(AppEvent::StateChanged {
                pane_id,
                agent,
                state,
                visible_blocker: false,
                visible_working: state == AgentState::Working,
                process_exited,
                observed_at: Instant::now(),
            });
            // The parked write is released, finds its fence tripped and completes.
            while f
                .app
                .state
                .supervisor
                .submits
                .get("restart-1-0-exit")
                .is_some_and(|receipt| receipt.state == SubmitState::Accepted)
            {
                f.pump_submit_event().await;
            }
            assert!(f.app.advance_agent_restart(Instant::now()), "{state:?}");
            let run = f.run();
            assert_eq!(
                run.panes[0].outcome,
                AgentRestartOutcome::Skipped,
                "{state:?}"
            );
            assert_eq!(run.panes[0].reason, Some(reason), "{state:?}");
            f.assert_no_write(0).await;
        }
    }

    #[tokio::test]
    async fn the_exit_waits_for_room_for_both_receipts() {
        // M1: with one free ledger slot the exit is not sent, so an exited agent never
        // finds no room for its relaunch receipt.
        let mut f = fixture(1);
        f.app.state.supervisor.submits.set_cap_for_test(1);
        assert_eq!(f.start(&[0]), Ok(1));
        assert!(f.app.advance_agent_restart(Instant::now()));
        let run = f.run();
        assert_eq!(run.panes[0].outcome, AgentRestartOutcome::Failed);
        assert_eq!(run.panes[0].error_code.as_deref(), Some("submit_capacity"));
        f.assert_no_write(0).await;

        // With room for both, the resume id stays held while the exit is out: no other
        // caller can take it or the last slot.
        let mut f = fixture(1);
        f.app.state.supervisor.submits.set_cap_for_test(2);
        assert_eq!(f.start(&[0]), Ok(1));
        assert!(f.app.advance_agent_restart(Instant::now()));
        f.expect_exit(0, "/exit").await;
        assert!(f.app.state.supervisor.submits.is_full());
        assert!(f
            .app
            .state
            .supervisor
            .submits
            .has_room_for("restart-1-0-resume"));
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(Instant::now()));
        assert_eq!(f.run().panes[0].outcome, AgentRestartOutcome::Restarted);
    }

    #[tokio::test]
    async fn an_exit_report_racing_the_enter_still_relaunches() {
        // M2: the exit's Enter reached the PTY and the agent's exit bumped the
        // generation before the waiter closed the fence: the receipt reads
        // indeterminate (generation changed during write), but the bytes were written.
        let mut f = fixture(1);
        assert_eq!(f.start(&[0]), Ok(1));
        assert!(f.app.advance_agent_restart(Instant::now()));
        let (text, enter) = f.exit_bytes(0, "/exit");
        assert_eq!(f.next_write(0).await, text);
        assert_eq!(f.next_write(0).await, enter);
        f.app.state.supervisor.submits.complete(
            "restart-1-0-exit",
            &Ok(()),
            crate::supervisor::fence::FenceSnapshot {
                committed: true,
                reason: Some(crate::supervisor::fence::FenceReason::GenerationChanged),
            },
            1,
            crate::supervisor::now_ms(),
        );
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(Instant::now()));
        assert_eq!(
            f.next_write(0).await,
            f.start_bytes(0, &["claude", "--resume", "sess-0"])
        );
        assert_eq!(f.run().panes[0].outcome, AgentRestartOutcome::Restarted);
    }

    #[tokio::test]
    async fn a_pane_moved_after_its_exit_relaunches_at_its_new_address() {
        // M3: the relaunch resolves the pane's current public id.
        let mut f = fixture(2);
        assert_eq!(f.start(&[0]), Ok(1));
        assert!(f.app.advance_agent_restart(Instant::now()));
        f.expect_exit(0, "/exit").await;
        let before = f.public(0);
        let tab_id = f.app.public_tab_id(1, 0).unwrap();
        let raw = f.app.handle_api_request(Request {
            id: "move".into(),
            method: Method::PaneMove(crate::api::schema::panes::PaneMoveParams {
                pane_id: before.clone(),
                destination: crate::api::schema::panes::PaneMoveDestination::Tab {
                    tab_id,
                    target_pane_id: None,
                    split: crate::api::schema::SplitDirection::Right,
                    ratio: None,
                },
                focus: false,
            }),
        });
        assert!(!raw.contains("\"error\""), "{raw}");
        assert_ne!(f.public(0), before);
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(Instant::now()));
        let run = f.run();
        assert_eq!(
            run.panes[0].outcome,
            AgentRestartOutcome::Restarted,
            "{run:?}"
        );
        assert_eq!(run.panes[0].pane_id, f.public(0));
    }

    #[tokio::test]
    async fn exit_timeout_sends_nothing_more() {
        let mut f = fixture(1);
        // `[session] restart_exit_timeout_ms`.
        f.app.set_agent_restart_timings(1500, 2000);
        assert_eq!(f.start(&[0]), Ok(1));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        f.expect_exit(0, "/exit").await;
        assert!(!f
            .app
            .advance_agent_restart(now + Duration::from_millis(1999)));
        assert!(f
            .app
            .advance_agent_restart(now + Duration::from_millis(2000)));
        let run = f.run();
        assert_eq!(run.panes[0].outcome, AgentRestartOutcome::Failed);
        assert_eq!(run.panes[0].reason, Some(AgentRestartReason::ExitTimeout));
        assert!(!run.active);
        f.assert_no_write(0).await;
    }

    #[tokio::test]
    async fn the_confirm_covers_the_exit_and_the_relaunch_of_a_latched_pane() {
        // Supervisor mode on and the owner typed in the pane before the plan: the sticky
        // latch is set, but the confirm is the one-time handoff for both writes.
        let mut f = fixture(1);
        crate::supervisor::set_enabled_for_test(Some(true));
        let activity = f.activity(0);
        activity.record_owner_input();
        activity.set_stamps_for_test(200, 100);
        assert!(activity.draft_latched());
        assert_eq!(f.start(&[0]), Ok(1));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        f.expect_exit(0, "/exit").await;
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(now));
        assert_eq!(
            f.next_write(0).await,
            f.start_bytes(0, &["claude", "--resume", "sess-0"])
        );
        let run = f.run();
        assert_eq!(
            run.panes[0].outcome,
            AgentRestartOutcome::Restarted,
            "{run:?}"
        );
        // agent.resume itself still honours the latch.
        assert!(activity.draft_latched());
    }

    #[tokio::test]
    async fn an_exit_still_queued_at_the_timeout_is_cancelled_not_sent_later() {
        // HIGH 3: the writer still holds the exit when the timeout passes. The run
        // cancels it and waits for the writer's outcome instead of moving on while the
        // exit can still land.
        let mut f = fixture(1);
        f.app.set_agent_restart_timings(1500, 1000);
        f.app.agent_restart.exit_hold = Some(Duration::from_millis(300));
        assert_eq!(f.start(&[0]), Ok(1));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        let at_timeout = now + Duration::from_millis(1000);
        assert!(!f.app.advance_agent_restart(at_timeout));
        assert_eq!(f.run().panes[0].outcome, AgentRestartOutcome::Exiting);
        while f
            .app
            .state
            .supervisor
            .submits
            .get("restart-1-0-exit")
            .is_some_and(|receipt| receipt.state == SubmitState::Accepted)
        {
            f.pump_submit_event().await;
        }
        assert!(f.app.advance_agent_restart(at_timeout));
        let run = f.run();
        assert_eq!(run.panes[0].outcome, AgentRestartOutcome::Failed);
        assert_eq!(run.panes[0].reason, Some(AgentRestartReason::ExitTimeout));
        assert!(!run.active);
        f.assert_no_write(0).await;
    }

    #[tokio::test]
    async fn a_committed_exit_past_the_timeout_is_followed_to_its_end() {
        // HIGH 3: the exit bytes reached the pane but the writer had not reported back
        // when the timeout passed. The run follows the write and relaunches the agent
        // that then left, instead of giving the pane up while its exit lands.
        let mut f = fixture(1);
        f.app.set_agent_restart_timings(1500, 1000);
        assert_eq!(f.start(&[0]), Ok(1));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        let (text, enter) = f.exit_bytes(0, "/exit");
        assert_eq!(f.next_write(0).await, text);
        assert_eq!(f.next_write(0).await, enter);
        let at_timeout = now + Duration::from_millis(1000);
        assert!(!f.app.advance_agent_restart(at_timeout));
        f.pump_submit_event().await;
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(at_timeout));
        assert_eq!(
            f.next_write(0).await,
            f.start_bytes(0, &["claude", "--resume", "sess-0"])
        );
        assert_eq!(f.run().panes[0].outcome, AgentRestartOutcome::Restarted);
    }

    #[tokio::test]
    async fn owner_input_during_the_exit_write_ends_the_delegation() {
        // HIGH 4: the owner typed after the exit text was committed; its Enter was still
        // written. No relaunch, and the ended session's delegation does not survive.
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
        assert_eq!(f.start(&[0]), Ok(1));
        assert!(f.app.advance_agent_restart(Instant::now()));
        let (text, enter) = f.exit_bytes(0, "/exit");
        assert_eq!(f.next_write(0).await, text);
        assert_eq!(f.next_write(0).await, enter);
        f.app.state.supervisor.submits.complete(
            "restart-1-0-exit",
            &Ok(()),
            crate::supervisor::fence::FenceSnapshot {
                committed: true,
                reason: Some(crate::supervisor::fence::FenceReason::OwnerInput),
            },
            1,
            crate::supervisor::now_ms(),
        );
        assert!(f.app.advance_agent_restart(Instant::now()));
        let run = f.run();
        assert_eq!(run.panes[0].outcome, AgentRestartOutcome::Skipped);
        assert_eq!(run.panes[0].reason, Some(AgentRestartReason::OwnerInput));
        assert!(f
            .app
            .state
            .supervisor
            .delegations
            .active(pane, crate::supervisor::now_ms())
            .is_none());
        f.agent_exits(0);
        f.assert_no_write(0).await;
    }

    #[tokio::test]
    async fn configured_stagger_spaces_the_panes() {
        let mut f = fixture(2);
        f.app.set_agent_restart_timings(300, 10_000);
        assert_eq!(f.start(&[0, 1]), Ok(2));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        f.expect_exit(0, "/exit").await;
        f.agent_exits(0);
        assert!(f.app.advance_agent_restart(now));
        f.next_write(0).await;
        assert!(!f
            .app
            .advance_agent_restart(now + Duration::from_millis(299)));
        assert!(f
            .app
            .advance_agent_restart(now + Duration::from_millis(300)));
        assert_eq!(f.run().panes[1].outcome, AgentRestartOutcome::Exiting);
    }

    #[tokio::test]
    async fn owner_input_cancels_one_pane_and_the_next_proceeds() {
        let mut f = fixture(2);
        assert_eq!(f.start(&[0, 1]), Ok(2));
        let now = Instant::now();
        assert!(f.app.advance_agent_restart(now));
        f.expect_exit(0, "/exit").await;
        // The owner types in pane 0 while it is exiting.
        f.activity(0).record_owner_input();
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

    #[tokio::test]
    async fn an_exited_session_loses_its_delegation_even_when_the_relaunch_is_cancelled() {
        // H7: the owner types after the exit was written; no relaunch, but the ended
        // session's delegation must not carry over to whatever runs next in the pane.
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
        assert_eq!(f.start(&[0]), Ok(1));
        assert!(f.app.advance_agent_restart(Instant::now()));
        f.expect_exit(0, "/exit").await;
        f.activity(0).record_owner_input();
        assert!(f.app.advance_agent_restart(Instant::now()));
        assert_eq!(
            f.run().panes[0].reason,
            Some(AgentRestartReason::OwnerInput)
        );
        assert!(f
            .app
            .state
            .supervisor
            .delegations
            .active(pane, crate::supervisor::now_ms())
            .is_none());
        f.assert_no_write(0).await;
    }

    #[tokio::test]
    async fn a_pane_closed_before_the_confirm_keeps_its_row() {
        // L1: a selected pane that is gone is reported, not dropped.
        let mut f = fixture(2);
        let plan_id = f.issue(&[Agent::Claude]);
        let ids = vec![f.public(0), f.public(1)];
        f.terminal(1).set_detected_state(None, AgentState::Unknown);
        assert_eq!(f.app.start_agent_restart(CLIENT, plan_id, &ids), Ok(1));
        let run = f.run();
        assert_eq!(run.panes.len(), 2);
        assert_eq!(run.panes[1].reason, Some(AgentRestartReason::PaneGone));
    }

    #[test]
    fn the_plan_schema_carries_the_agent_limit() {
        // LOW 6: the published schema refuses what the server refuses.
        let schema =
            serde_json::to_value(schemars::schema_for!(AgentRestartPlanParams)).expect("schema");
        assert_eq!(
            schema["properties"]["agents"]["maxItems"],
            serde_json::json!(MAX_REQUESTED_AGENTS)
        );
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
