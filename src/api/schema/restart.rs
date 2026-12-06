//! Fork: "restart agents" plan and run report (0.3.5 spec 04). The plan is read-only and
//! available through `agent.restart_plan`; a restart runs only when the owner confirms it
//! in an attached Kelpie window, never through the API.

use serde::{Deserialize, Serialize};

/// Parameters for `agent.restart_plan`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentRestartPlanParams {
    /// Agent labels to plan for (claude, codex, agy, ...). Empty means claude. At most
    /// 16 entries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 16))]
    pub agents: Vec<String>,
}

/// What a restart would do, pane by pane, plus the current or last run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentRestartPlan {
    /// Most panes one run restarts; the owner selects at most this many.
    pub pane_cap: u32,
    /// Agent panes of the requested agents, in workspace order.
    pub panes: Vec<AgentRestartPlanPane>,
    /// The active run, or the last finished one, of this server process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<AgentRestartRunReport>,
}

/// One pane in a restart plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentRestartPlanPane {
    pub pane_id: String,
    pub workspace_id: String,
    /// Workspace label as shown in the sidebar.
    pub workspace_label: String,
    pub agent: String,
    pub action: AgentRestartAction,
    /// Why the pane is skipped; absent for `restart`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AgentRestartReason>,
    /// The pane is delegated to the supervisor; a restart ends the delegation.
    #[serde(default)]
    pub delegated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentRestartAction {
    Restart,
    Skip,
    #[serde(other)]
    Unknown,
}

/// Skip, failure and evidence codes of a restart plan or run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentRestartReason {
    /// Relaunched; the agent reported the requested session id.
    Verified,
    /// Relaunched; no session report yet.
    Pending,
    /// Relaunched; the agent reported a different session id first.
    Mismatch,
    /// The agent waits for the owner (never touched).
    Blocked,
    /// The agent is working (busy panes are always skipped).
    Working,
    /// The agent state is unknown or a launch is still pending.
    NotReady,
    /// The prompt has text, its state is unknown, or the owner typed in the pane.
    DraftNotClean,
    /// No session id was reported by the agent's integration (or not an official one).
    NoSession,
    /// The reported session id is not safe to put on a command line.
    InvalidSessionId,
    /// The agent has no verified exit command or resume command.
    UnsupportedAgent,
    /// Profile data exists but restart waits for a live smoke test (agy).
    AgentUnverified,
    /// Beyond the per-run pane cap.
    Cap,
    /// The pane hosts a different agent or session than the owner reviewed.
    SessionChanged,
    /// The agent is the pane's root process, or the pane's shell would not take the
    /// prompt back: exiting would close or strand the pane.
    NoShell,
    /// The owner typed in the pane during its step.
    OwnerInput,
    /// The pane is gone or changed since the plan.
    PaneGone,
    /// The exit command was refused by the supervised-write gates (`error_code`).
    ExitRejected,
    /// The agent was still running when the exit timeout passed; nothing else was sent.
    ExitTimeout,
    /// The shell was not back in front, or the owner typed, before the relaunch.
    RelaunchNotReady,
    /// The start path refused the relaunch (`error_code`).
    StartError,
    /// The relaunch command was sent but the start path then failed.
    StartUnconfirmed,
    #[serde(other)]
    Unknown,
}

/// The active or last restart run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentRestartRunReport {
    pub active: bool,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// One entry per pane the owner confirmed, in run order.
    pub panes: Vec<AgentRestartRunPane>,
}

/// Progress or result of one pane in a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentRestartRunPane {
    pub pane_id: String,
    pub agent: String,
    pub outcome: AgentRestartOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AgentRestartReason>,
    /// Rejection code of the exit write or the start path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// Receipt of the exit command (`agent.submit_status`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_submit_id: Option<String>,
    /// Receipt of the relaunch (`agent.submit_status`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_submit_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentRestartOutcome {
    Queued,
    Exiting,
    Restarted,
    Skipped,
    Failed,
    #[serde(other)]
    Unknown,
}

impl AgentRestartReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Pending => "pending",
            Self::Mismatch => "mismatch",
            Self::Blocked => "blocked",
            Self::Working => "working",
            Self::NotReady => "not_ready",
            Self::DraftNotClean => "draft_not_clean",
            Self::NoSession => "no_session",
            Self::InvalidSessionId => "invalid_session_id",
            Self::UnsupportedAgent => "unsupported_agent",
            Self::AgentUnverified => "agent_unverified",
            Self::Cap => "cap",
            Self::SessionChanged => "session_changed",
            Self::NoShell => "no_shell",
            Self::OwnerInput => "owner_input",
            Self::PaneGone => "pane_gone",
            Self::ExitRejected => "exit_rejected",
            Self::ExitTimeout => "exit_timeout",
            Self::RelaunchNotReady => "relaunch_not_ready",
            Self::StartError => "start_error",
            Self::StartUnconfirmed => "start_unconfirmed",
            Self::Unknown => "unknown",
        }
    }
}

impl AgentRestartOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Exiting => "exiting",
            Self::Restarted => "restarted",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}
