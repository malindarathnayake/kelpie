mod actions;
mod claude_settings;
mod command;
mod config_edit;
mod config_file;
mod env;
mod file_ops;
mod opencode_config;
mod registry;
mod retired;
mod targets;
mod types;

pub(crate) use actions::{install_target, uninstall_retired_letta, uninstall_target};
#[cfg(test)]
pub(crate) use env::integration_env_lock;
pub(crate) use env::{
    apply_pane_base_env, claude_dir, codex_dir, home_dir, KELPIE_PANE_ID_ENV_VAR,
    KELPIE_TAB_ID_ENV_VAR, KELPIE_WORKSPACE_ID_ENV_VAR,
};
pub(crate) use registry::{
    installed_integration_statuses, integration_recommendations, integration_target_label,
    print_outdated_update_notice,
};
pub(crate) use retired::{
    install_error as retired_install_error, installed_retired_integrations,
    RetiredIntegrationStatus,
};
pub(crate) use types::{IntegrationRecommendation, IntegrationStatus, IntegrationStatusKind};

/// CLI label of the Letta integration removed in 0.3.5. It was never part of
/// the frozen `IntegrationTarget` enum, so the CLI handles it by name.
pub(crate) const RETIRED_LETTA_LABEL: &str = "letta";

const PI_EXTENSION_INSTALL_NAME: &str = "kelpie-agent-state.ts";
const PI_EXTENSION_ASSET: &str = include_str!("assets/pi/kelpie-agent-state.ts");
const PI_INTEGRATION_VERSION: u32 = 9;
const CLAUDE_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const CLAUDE_HOOK_ASSET: &str = if cfg!(windows) {
    include_str!("assets/claude/kelpie-agent-state.ps1")
} else {
    include_str!("assets/claude/kelpie-agent-state.sh")
};
const CLAUDE_INTEGRATION_VERSION: u32 = 14;
const CODEX_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const CODEX_HOOK_ASSET: &str = if cfg!(windows) {
    include_str!("assets/codex/kelpie-agent-state.ps1")
} else {
    include_str!("assets/codex/kelpie-agent-state.sh")
};
const CODEX_INTEGRATION_VERSION: u32 = 11;
const COPILOT_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const COPILOT_HOOK_ASSET: &str = if cfg!(windows) {
    include_str!("assets/copilot/kelpie-agent-state.ps1")
} else {
    include_str!("assets/copilot/kelpie-agent-state.sh")
};
const COPILOT_INTEGRATION_VERSION: u32 = 5;
const COPILOT_HOOK_EVENTS: [&str; 1] = ["SessionStart"];
const COPILOT_REMOVED_LIFECYCLE_HOOK_EVENTS: [&str; 9] = [
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "agentStop",
    "SessionEnd",
    "notification",
    "sessionStart",
];
const OPENCODE_PLUGIN_INSTALL_NAME: &str = "kelpie-agent-state.js";
const OPENCODE_PLUGIN_ASSET: &str = include_str!("assets/opencode/kelpie-agent-state.js");
const OPENCODE_TUI_PLUGIN_INSTALL_NAME: &str = "kelpie-tui-session.js";
const OPENCODE_TUI_PLUGIN_SPEC: &str = "./kelpie-tui-session.js";
const OPENCODE_TUI_PLUGIN_ASSET: &str = include_str!("assets/opencode/kelpie-tui-session.js");
const OPENCODE_V2_TUI_PLUGIN_DIR: &str = "kelpie-opencode";
const OPENCODE_V2_TUI_PLUGIN_SPEC: &str = "./kelpie-opencode";
const OPENCODE_V2_TUI_PLUGIN_ASSET: &str = include_str!("assets/opencode/tui.js");
const OPENCODE_INTEGRATION_VERSION: u32 = 13;
const HERMES_PLUGIN_INSTALL_NAME: &str = "kelpie-agent-state";
const HERMES_PLUGIN_MANIFEST_INSTALL_NAME: &str = "plugin.yaml";
const HERMES_PLUGIN_INIT_INSTALL_NAME: &str = "__init__.py";
const HERMES_PLUGIN_MANIFEST_ASSET: &str = include_str!("assets/hermes/plugin.yaml");
const HERMES_PLUGIN_INIT_ASSET: &str = include_str!("assets/hermes/__init__.py");
const HERMES_INTEGRATION_VERSION: u32 = 5;
const QWEN_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-session.ps1"
} else {
    "kelpie-agent-session.sh"
};
const QWEN_HOOK_ASSET: &str = if cfg!(windows) {
    include_str!("assets/qwen/kelpie-agent-session.ps1")
} else {
    include_str!("assets/qwen/kelpie-agent-session.sh")
};
const QWEN_INTEGRATION_VERSION: u32 = 3;
const QWEN_HOOK_EVENTS: [(&str, &str); 1] = [("SessionStart", "session")];
const CURSOR_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const CURSOR_HOOK_ASSET: &str = if cfg!(windows) {
    include_str!("assets/cursor/kelpie-agent-state.ps1")
} else {
    include_str!("assets/cursor/kelpie-agent-state.sh")
};
const CURSOR_INTEGRATION_VERSION: u32 = 4;
#[cfg(windows)]
const ANTIGRAVITY_CLI_HOOK_INSTALL_NAME: &str = "kelpie-agent-state.ps1";
#[cfg(not(windows))]
const ANTIGRAVITY_CLI_HOOK_INSTALL_NAME: &str = "kelpie-agent-state.sh";
#[cfg(windows)]
const ANTIGRAVITY_CLI_HOOK_ASSET: &str =
    include_str!("assets/antigravity_cli/kelpie-agent-state.ps1");
#[cfg(not(windows))]
const ANTIGRAVITY_CLI_HOOK_ASSET: &str =
    include_str!("assets/antigravity_cli/kelpie-agent-state.sh");
const ANTIGRAVITY_CLI_INTEGRATION_VERSION: u32 = 6;
/// Antigravity CLI keys `hooks.json` by hook name, so every Kelpie entry lives
/// under one Kelpie-owned block that install rewrites and uninstall removes.
const ANTIGRAVITY_CLI_HOOK_BLOCK_NAME: &str = "kelpie";
const ANTIGRAVITY_CLI_HOOK_TIMEOUT_SEC: u64 = 10;
/// `(event, reported action)`. No lifecycle state: Antigravity CLI has no blocked
/// event, `PostInvocation` is skipped on interruption, and `Stop` is end-of-turn
/// rather than process exit, so screen detection owns agent state.
/// - `PreInvocation` (`invocation`) carries `conversationId` for the session
///   report and `lastUserInput` for the prompt report. It fires before every
///   model call of a turn; `kelpie pane report-prompt-submitted` reports only
///   the first one of each turn.
/// - `Stop` (`stop`) ends that turn, so an identical next prompt is reported.
///
/// Both take a flat handler list; only the `PreToolUse`/`PostToolUse` events
/// accept a `matcher`/`hooks` wrapper, and sending one here would invalidate
/// the whole file. One handler per event keeps the per-model-call cost to one
/// hook process.
///
/// Cost: `PreInvocation` runs once per model call, so keep this hook cheap.
/// Neither handler may print a decision: an unexpected decision on `Stop` could
/// extend the turn and spend model quota (the hook prints `{}`; not yet
/// confirmed against a live agy).
const ANTIGRAVITY_CLI_HOOK_EVENTS: [(&str, &str); 2] =
    [("PreInvocation", "invocation"), ("Stop", "stop")];
const INTEGRATION_VERSION_MARKER: &str = "KELPIE_INTEGRATION_VERSION=";
const GROK_HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "kelpie-agent-state.ps1"
} else {
    "kelpie-agent-state.sh"
};
const GROK_HOOK_CONFIG_INSTALL_NAME: &str = "kelpie.json";
const GROK_HOOK_ASSET: &str = if cfg!(windows) {
    include_str!("assets/grok/kelpie-agent-state.ps1")
} else {
    include_str!("assets/grok/kelpie-agent-state.sh")
};
const GROK_INTEGRATION_VERSION: u32 = 4;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
