#[cfg(unix)]
use serde::{Deserialize, Serialize};

/// Long-lived pane runtime transferred during server replacement.
///
/// Handoff preserves server-owned session state such as PTYs, processes, agent
/// identity, and durable plugin/session metadata. It intentionally does not
/// preserve transient coordination such as in-flight requests, waits,
/// subscriptions, client sockets, or pane-to-pane messages; clients reconnect
/// and retry those operations after replacement.
#[cfg(unix)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HandoffRuntimeState {
    pub pane_id: u32,
    pub child_pid: u32,
    pub rows: u16,
    pub cols: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    #[serde(default)]
    pub keyboard_protocol_flags: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_protocol_ansi: Option<String>,
    /// The primary screen's kitty stack when `input_state` shows the
    /// alternate screen; `keyboard_protocol_ansi` then holds the alternate
    /// screen's. Absent from servers before this field, which then lose it,
    /// and ignored by them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_keyboard_protocol_ansi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_state: Option<crate::pane::InputState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_history_ansi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_state: Option<crate::terminal::state::HandoffAgentState>,
    /// The shell's input modes kept while an agent runs, so the agent's exit
    /// on the new server restores them. Absent from servers before this
    /// field, which then restore none, and ignored by them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_input_modes: Option<crate::pane::AgentInputModeHandoff>,
}

#[cfg(unix)]
impl HandoffRuntimeState {
    pub fn with_pane_id(mut self, pane_id: crate::layout::PaneId) -> Self {
        self.pane_id = pane_id.raw();
        self
    }
}

#[derive(Debug)]
pub(crate) struct ImportedHandoffRuntime {
    #[cfg(unix)]
    pub master_fd: std::os::fd::RawFd,
    #[cfg(unix)]
    pub state: HandoffRuntimeState,
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn state_with_primary_stack() -> HandoffRuntimeState {
        HandoffRuntimeState {
            pane_id: 1,
            child_pid: 2,
            rows: 24,
            cols: 80,
            cell_width_px: 8,
            cell_height_px: 16,
            keyboard_protocol_flags: 7,
            keyboard_protocol_ansi: Some("\x1b[>7u".into()),
            primary_keyboard_protocol_ansi: Some("\x1b[=1u".into()),
            input_state: None,
            terminal_title: None,
            initial_history_ansi: None,
            agent_state: None,
            agent_input_modes: Some(crate::pane::AgentInputModeHandoff::default()),
        }
    }

    #[test]
    fn a_state_from_a_server_without_the_primary_stack_still_loads() {
        let mut value = serde_json::to_value(state_with_primary_stack()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("primary_keyboard_protocol_ansi");

        let older: HandoffRuntimeState = serde_json::from_value(value).unwrap();

        assert!(older.primary_keyboard_protocol_ansi.is_none());
        assert_eq!(older.keyboard_protocol_ansi.as_deref(), Some("\x1b[>7u"));
    }

    #[test]
    fn an_older_server_ignores_the_primary_stack() {
        /// The fields servers before `primary_keyboard_protocol_ansi` decode,
        /// frozen here so the new field stays ignorable by them.
        #[derive(Deserialize)]
        #[allow(dead_code)] // Only decoding is under test.
        struct PrePrimaryStackState {
            pane_id: u32,
            child_pid: u32,
            rows: u16,
            cols: u16,
            cell_width_px: u32,
            cell_height_px: u32,
            #[serde(default)]
            keyboard_protocol_flags: u16,
            #[serde(default)]
            keyboard_protocol_ansi: Option<String>,
        }

        let encoded = serde_json::to_vec(&state_with_primary_stack()).unwrap();
        let older: PrePrimaryStackState = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(older.keyboard_protocol_ansi.as_deref(), Some("\x1b[>7u"));
    }

    #[test]
    fn a_state_from_a_server_without_the_input_mode_guard_still_loads() {
        let mut value = serde_json::to_value(state_with_primary_stack()).unwrap();
        assert!(value
            .as_object_mut()
            .unwrap()
            .remove("agent_input_modes")
            .is_some());

        let older: HandoffRuntimeState = serde_json::from_value(value).unwrap();

        assert!(older.agent_input_modes.is_none());
        assert_eq!(
            older.primary_keyboard_protocol_ansi.as_deref(),
            Some("\x1b[=1u")
        );
    }

    #[test]
    fn an_older_server_ignores_the_input_mode_guard() {
        /// The fields servers before `agent_input_modes` decode, frozen here
        /// so the new field stays ignorable by them.
        #[derive(Deserialize)]
        #[allow(dead_code)] // Only decoding is under test.
        struct PreInputModeGuardState {
            pane_id: u32,
            child_pid: u32,
            rows: u16,
            cols: u16,
            cell_width_px: u32,
            cell_height_px: u32,
            #[serde(default)]
            keyboard_protocol_flags: u16,
            #[serde(default)]
            keyboard_protocol_ansi: Option<String>,
            #[serde(default)]
            primary_keyboard_protocol_ansi: Option<String>,
            #[serde(default)]
            input_state: Option<crate::pane::InputState>,
            #[serde(default)]
            terminal_title: Option<String>,
            #[serde(default)]
            initial_history_ansi: Option<String>,
            #[serde(default)]
            agent_state: Option<serde_json::Value>,
        }

        let encoded = serde_json::to_vec(&state_with_primary_stack()).unwrap();
        assert!(String::from_utf8_lossy(&encoded).contains("agent_input_modes"));
        let older: PreInputModeGuardState = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(
            older.primary_keyboard_protocol_ansi.as_deref(),
            Some("\x1b[=1u")
        );
    }
}
