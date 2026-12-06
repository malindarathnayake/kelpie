//! Fork (0.3.5): sidebar filter row. Layout, hit-testing, navigation and key bindings
//! with rows hidden. Every clock is injected.

use super::*;
use crate::api::schema::{AgentStatus, Method};
use crate::client::shell::sidebar_filter::FilterChip;
use crate::detect::Agent;
use crate::workspace_filter::ActivityGroup;
use std::time::Instant;

const NOW_MS: u64 = 1_800_000_000_000;
const MIN: u64 = 60_000;
const HOUR: u64 = 60 * MIN;

fn ws(number: usize, label: &str, status: AgentStatus, idle_ms: u64) -> ClientShellWorkspace {
    let mut workspace = snapshot().workspaces[0].clone();
    workspace.workspace_id = format!("ws_{number}");
    workspace.active_tab_id = format!("tab_{number}");
    workspace.number = number;
    workspace.label = label.into();
    workspace.branch = None;
    workspace.focused = number == 1;
    workspace.agent_status = status;
    workspace.last_activity_ms = Some(NOW_MS - idle_ms);
    workspace
}

fn agent(workspace: usize, label: &str, status: AgentStatus) -> ClientShellAgent {
    ClientShellAgent {
        pane_id: format!("pane_{workspace}"),
        workspace_id: format!("ws_{workspace}"),
        tab_id: format!("tab_{workspace}"),
        name: None,
        display_agent: Some(label.into()),
        agent: Some(label.into()),
        title: Some("api title only".into()),
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: status,
        state_change_seq: 0,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: false,
    }
}

/// Six spaces: focused claude working, codex idle, plain shell 30h idle, claude idle on a
/// search branch, a custom agent 40h idle, and codex blocked.
fn filter_snapshot() -> ClientShellSnapshot {
    let mut projected = snapshot();
    let mut mobile = ws(4, "mobile-app", AgentStatus::Idle, 3 * HOUR);
    mobile.branch = Some("feat/search".into());
    projected.workspaces = vec![
        ws(1, "billing-api", AgentStatus::Working, MIN),
        ws(2, "telemetry", AgentStatus::Idle, 2 * HOUR),
        ws(3, "docs-site", AgentStatus::Idle, 30 * HOUR),
        mobile,
        ws(5, "infra", AgentStatus::Idle, 40 * HOUR),
        ws(6, "erp-ui", AgentStatus::Blocked, 10 * MIN),
    ];
    projected.focused_workspace_id = Some("ws_1".into());
    projected.agents = vec![
        agent(1, "claude", AgentStatus::Working),
        agent(2, "codex", AgentStatus::Idle),
        agent(4, "claude", AgentStatus::Idle),
        agent(5, "my-bot", AgentStatus::Idle),
        agent(6, "codex", AgentStatus::Blocked),
    ];
    projected
}

fn shell_with(snapshot: ClientShellSnapshot) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.sidebar_test_clock = Some((Instant::now(), NOW_MS));
    state.set_snapshot(Box::new(snapshot));
    state.set_pane_surface(surface());
    state
}

fn press(state: &mut ClientShellState, code: KeyCode, modifiers: KeyModifiers) -> ClientShellInput {
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        code, modifiers,
    ))])
}

fn type_text(state: &mut ClientShellState, text: &str) {
    for character in text.chars() {
        press(state, KeyCode::Char(character), KeyModifiers::empty());
    }
}

fn open_filter(state: &mut ClientShellState) {
    let (prefix_key, prefix_modifiers) = state.config.keybinds.prefix[0];
    press(state, prefix_key, prefix_modifiers);
    press(state, KeyCode::Char('/'), KeyModifiers::empty());
    assert!(
        state.sidebar_filter.text_focused(),
        "prefix+/ focuses the text"
    );
}

fn click(state: &mut ClientShellState, rect: Rect) -> ClientShellInput {
    let event = |kind| {
        RawInputEvent::Mouse(crossterm::event::MouseEvent {
            kind,
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::empty(),
        })
    };
    state.handle_raw_events(vec![
        event(MouseEventKind::Down(MouseButton::Left)),
        event(MouseEventKind::Up(MouseButton::Left)),
    ])
}

fn focus_requests(outcome: &ClientShellInput) -> Vec<String> {
    outcome
        .actions
        .iter()
        .filter_map(|action| match action {
            ClientShellAction::Endpoint { request, .. } => match &request.method {
                Method::WorkspaceFocus(target) => Some(target.workspace_id.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn sidebar_text(state: &mut ClientShellState) -> Vec<String> {
    let frame = state.compose(110, 30).expect("frame");
    let width = state.hits.sidebar_divider.x as usize;
    frame_rows(&frame)
        .into_iter()
        .map(|row| {
            row.chars()
                .take(width)
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn hit_ids(state: &ClientShellState) -> Vec<String> {
    state
        .hits
        .workspaces
        .iter()
        .map(|hit| hit.workspace_id.clone())
        .collect()
}

fn chip_rect(state: &ClientShellState, chip: FilterChip) -> Rect {
    state
        .hits
        .sidebar_filter_chips
        .iter()
        .find(|(_, candidate)| *candidate == chip)
        .map(|(rect, _)| *rect)
        .unwrap_or_else(|| panic!("chip {chip:?} not drawn"))
}

fn click_chip(state: &mut ClientShellState, chip: FilterChip) -> ClientShellInput {
    let rect = chip_rect(state, chip);
    click(state, rect)
}

fn focus_workspace(state: &mut ClientShellState, workspace_id: &str) {
    // Same revision so the retained pane surface still pairs with the snapshot.
    let mut projected = state.snapshot.as_deref().expect("snapshot").clone();
    for workspace in &mut projected.workspaces {
        workspace.focused = workspace.workspace_id == workspace_id;
    }
    projected.focused_workspace_id = Some(workspace_id.into());
    state.set_snapshot(Box::new(projected));
}

#[test]
fn closed_filter_leaves_the_sidebar_untouched() {
    let mut state = shell_with(filter_snapshot());
    let lines = sidebar_text(&mut state);
    assert!(state
        .sidebar_filter
        .view_for(&ClientEndpointId::Local)
        .is_none());
    assert_eq!(lines[0].trim(), "spaces");
    assert_eq!(hit_ids(&state).len(), 6);
    assert!(state.hits.sidebar_filter_chips.is_empty());
    assert_eq!(state.hits.sidebar_filter_row, Rect::default());
}

#[test]
fn text_search_hides_rows_and_counts_them_in_the_header() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    type_text(&mut state, "SEARCH");
    let lines = sidebar_text(&mut state);
    let text = lines.join("\n");
    assert!(
        lines[0].contains("4 hidden · reset"),
        "focused billing-api stays dimmed and uncounted:\n{text}"
    );
    assert!(lines[1].contains("/ SEARCH"), "{text}");
    assert_eq!(hit_ids(&state), ["ws_1", "ws_4"], "{text}");
    let frame = state.compose(110, 30).expect("frame");
    let cursor = frame.cursor.clone().expect("text cursor");
    assert_eq!(cursor.y, state.hits.sidebar_filter_row.y);
}

#[test]
fn pane_titles_are_not_searched() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    type_text(&mut state, "title");
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1"], "only the dimmed focused row");
}

#[test]
fn clicking_a_visible_row_focuses_the_drawn_space() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Agent(Agent::Codex));
    let lines = sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_1", "ws_2", "ws_6"],
        "{}",
        lines.join("\n")
    );
    assert!(lines[0].contains("3 hidden"), "{}", lines[0]);
    let rows = state
        .hits
        .workspaces
        .iter()
        .map(|hit| (hit.rect, hit.workspace_id.clone()))
        .collect::<Vec<_>>();
    for (rect, workspace_id) in rows {
        let outcome = click(&mut state, rect);
        if workspace_id != "ws_1" {
            assert_eq!(focus_requests(&outcome), [workspace_id]);
        }
    }
}

#[test]
fn agent_chips_are_built_in_only_with_one_other_chip() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    sidebar_text(&mut state);
    let chips = state
        .hits
        .sidebar_filter_chips
        .iter()
        .map(|(_, chip)| *chip)
        .collect::<Vec<_>>();
    assert_eq!(
        chips,
        [
            FilterChip::Agent(Agent::Claude),
            FilterChip::Agent(Agent::Codex),
            FilterChip::Other,
            FilterChip::Activity(ActivityGroup::Active),
            FilterChip::Activity(ActivityGroup::Recent),
            FilterChip::Activity(ActivityGroup::Stale),
        ]
    );
    let lines = sidebar_text(&mut state);
    let chip_row = &lines[state.hits.sidebar_filter_row.y as usize + 1];
    assert!(
        !chip_row.contains("my"),
        "custom labels never become chip text: {chip_row}"
    );
    click_chip(&mut state, FilterChip::Other);
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_5"]);
}

#[test]
fn activity_chips_use_the_filter_cutoff() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Stale));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_3", "ws_5"], "idle past 24h");
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Active));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_6"], "working or blocked");

    state.config.filter_stale_after_ms = HOUR;
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1"], "nothing idle under an hour");
}

#[test]
fn next_and_previous_workspace_skip_hidden_spaces() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Agent(Agent::Codex));
    sidebar_text(&mut state);
    let mut outcome = ClientShellInput::default();
    let next = crate::input::KeybindMatch::Action(crate::input::KeybindAction::NextWorkspace);
    let previous =
        crate::input::KeybindMatch::Action(crate::input::KeybindAction::PreviousWorkspace);
    state.record_binding(next.clone(), &mut outcome);
    assert_eq!(focus_requests(&outcome), ["ws_2"]);
    focus_workspace(&mut state, "ws_2");
    sidebar_text(&mut state);
    let mut outcome = ClientShellInput::default();
    state.record_binding(next, &mut outcome);
    assert_eq!(focus_requests(&outcome), ["ws_6"]);
    focus_workspace(&mut state, "ws_6");
    sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_2", "ws_6"],
        "billing-api lost focus and is hidden now"
    );
    let mut outcome = ClientShellInput::default();
    state.record_binding(previous, &mut outcome);
    assert_eq!(focus_requests(&outcome), ["ws_2"]);
}

#[test]
fn navigate_mode_moves_through_visible_spaces_only() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    type_text(&mut state, "a");
    press(&mut state, KeyCode::Enter, KeyModifiers::empty());
    sidebar_text(&mut state);
    let visible = hit_ids(&state);
    assert_eq!(
        visible,
        ["ws_1", "ws_4", "ws_5"],
        "billing-api, mobile-app, infra"
    );
    let mut seen = Vec::new();
    for _ in 0..visible.len() {
        state.move_navigate_workspace(1);
        seen.push(
            state
                .navigate_workspace_id
                .as_ref()
                .expect("target")
                .workspace_id
                .clone(),
        );
    }
    seen.sort();
    assert_eq!(seen, visible);
}

#[test]
fn esc_clears_and_closes_and_reset_link_clears() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    type_text(&mut state, "zzz");
    let lines = sidebar_text(&mut state);
    let text = lines.join("\n");
    assert!(text.contains("no matching spaces"), "{text}");
    assert!(text.contains("esc to reset"), "{text}");
    assert_eq!(hit_ids(&state), ["ws_1"], "the focused row stays, dimmed");
    let outcome = press(&mut state, KeyCode::Esc, KeyModifiers::empty());
    assert!(outcome.actions.is_empty(), "esc never reaches the pane");
    sidebar_text(&mut state);
    assert!(!state.sidebar_filter.row_visible());
    assert_eq!(hit_ids(&state).len(), 6);

    open_filter(&mut state);
    type_text(&mut state, "api");
    press(&mut state, KeyCode::Enter, KeyModifiers::empty());
    sidebar_text(&mut state);
    assert!(state.sidebar_filter.focus.is_none(), "enter leaves the row");
    let reset = state.hits.sidebar_filter_reset;
    assert_ne!(reset, Rect::default());
    click(&mut state, reset);
    sidebar_text(&mut state);
    assert!(!state.sidebar_filter.is_active());
    assert_eq!(hit_ids(&state).len(), 6);
}

#[test]
fn typing_in_the_filter_never_reaches_the_pane() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    let outcome = state.handle_raw_events(vec![
        RawInputEvent::Key(crate::input::TerminalKey::new(
            KeyCode::Char('a'),
            KeyModifiers::empty(),
        )),
        RawInputEvent::Text(crate::input::TextCommit::new(String::from("pi"))),
        RawInputEvent::Paste(" x".into()),
    ]);
    assert!(outcome.actions.is_empty(), "{:?}", outcome.actions.len());
    assert_eq!(state.sidebar_filter.text_value(), "api x");
}

#[test]
fn tab_walks_the_chips_and_space_toggles_them() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    sidebar_text(&mut state);
    press(&mut state, KeyCode::Tab, KeyModifiers::empty());
    press(&mut state, KeyCode::Right, KeyModifiers::empty());
    press(&mut state, KeyCode::Char(' '), KeyModifiers::empty());
    assert!(state
        .sidebar_filter
        .chip_selected(FilterChip::Agent(Agent::Codex)));
    press(&mut state, KeyCode::BackTab, KeyModifiers::SHIFT);
    press(&mut state, KeyCode::BackTab, KeyModifiers::SHIFT);
    assert!(state.sidebar_filter.text_focused());
}

#[test]
fn a_worktree_parent_stays_while_a_member_matches() {
    let mut projected = filter_snapshot();
    let worktree = |linked: bool| ClientShellWorktree {
        key: "repo".into(),
        label: "repo".into(),
        is_linked_worktree: linked,
    };
    projected.workspaces[1].worktree = Some(worktree(false));
    projected.workspaces[3].worktree = Some(worktree(true));
    let mut state = shell_with(projected);
    open_filter(&mut state);
    type_text(&mut state, "mobile");
    sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_1", "ws_2", "ws_4"],
        "telemetry is the parent"
    );
}

#[test]
fn federated_sidebar_filters_each_machine() {
    let mut state = shell_with(filter_snapshot());
    let profile = crate::client::endpoint::SavedSshEndpoint {
        id: crate::client::endpoint::ProfileId::parse("0123456789abcdef0123456789abcdef").unwrap(),
        label: "Build".into(),
        target: "dev@build.example".into(),
        session: "agents".into(),
        enabled: true,
    };
    let endpoint_id = ClientEndpointId::Ssh(profile.id.clone());
    state.set_endpoint_catalog(&[profile]);
    state.set_endpoint_status(&endpoint_id, ClientEndpointStatus::Online);
    let mut remote = filter_snapshot();
    remote.boot_id = "remote-boot".into();
    remote.workspaces[1].label = "remote-telemetry".into();
    state.set_endpoint_snapshot(&endpoint_id, Box::new(remote));
    open_filter(&mut state);
    type_text(&mut state, "telemetry");
    let lines = sidebar_text(&mut state);
    let text = lines.join("\n");
    assert!(lines[0].contains("hidden · reset"), "{text}");
    let hits = state
        .hits
        .workspaces
        .iter()
        .map(|hit| (hit.endpoint_id.is_local(), hit.workspace_id.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        hits,
        [(true, "ws_1"), (true, "ws_2"), (false, "ws_2")],
        "{text}"
    );
    assert!(
        lines[0].contains("9 hidden"),
        "remote focus is not kept:\n{text}"
    );

    state.set_endpoint_status(&endpoint_id, ClientEndpointStatus::Reconnecting);
    let lines = sidebar_text(&mut state);
    assert!(
        lines[0].contains("4 hidden"),
        "offline machines are neither shown nor counted:\n{}",
        lines.join("\n")
    );
}

#[test]
fn prefix_slash_is_the_default_and_help_keeps_prefix_question_mark() {
    let config = Config::default();
    let keybinds = config.keybinds();
    let slash = crate::input::TerminalKey::new(KeyCode::Char('/'), KeyModifiers::empty());
    assert!(matches!(
        crate::input::resolve_prefix_binding(&keybinds, &slash),
        Some(crate::input::KeybindMatch::Action(
            crate::input::KeybindAction::SearchWorkspaces
        ))
    ));
    let question = crate::input::TerminalKey::new(KeyCode::Char('?'), KeyModifiers::SHIFT);
    assert!(matches!(
        crate::input::resolve_prefix_binding(&keybinds, &question),
        Some(crate::input::KeybindMatch::Action(
            crate::input::KeybindAction::Help
        ))
    ));
}

#[test]
fn a_custom_command_on_prefix_slash_keeps_the_key() {
    // A user binding displaces a default binding silently, so an existing custom
    // command on prefix+/ keeps working and the filter is left unbound.
    let config: Config = toml::from_str(
        r#"
[[keys.command]]
key = "prefix+/"
command = "echo mine"
"#,
    )
    .expect("config");
    let diagnostics = config.collect_diagnostics();
    let keybinds = config.keybinds();
    assert_eq!(keybinds.custom_commands.len(), 1);
    assert!(keybinds.search_workspaces.bindings.is_empty());
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let unbound: Config = toml::from_str("[keys]\nsearch_workspaces = \"\"\n").expect("config");
    assert!(unbound.keybinds().search_workspaces.bindings.is_empty());
}

#[test]
fn filter_stale_after_defaults_to_a_day_and_parses_durations() {
    let config = Config::default();
    assert_eq!(config.ui.filter_stale_after.as_millis(), 24 * HOUR);
    assert_eq!(
        config.ui.stale_after.as_millis(),
        2 * HOUR,
        "badge unchanged"
    );
    let config: Config = toml::from_str("[ui]\nfilter_stale_after = \"36h\"\n").expect("config");
    assert_eq!(config.ui.filter_stale_after.as_millis(), 36 * HOUR);
    let state = ClientShellState::new(ClientShellConfig::from_config(&config));
    assert_eq!(state.config.filter_stale_after_ms, 36 * HOUR);
}

#[test]
fn the_visible_set_is_rebuilt_only_when_its_inputs_change() {
    let mut state = shell_with(filter_snapshot());
    for _ in 0..3 {
        sidebar_text(&mut state);
    }
    assert_eq!(state.sidebar_filter.builds, 0, "closed filter: no work");
    open_filter(&mut state);
    type_text(&mut state, "api");
    let after_typing = state.sidebar_filter.builds;
    for _ in 0..5 {
        sidebar_text(&mut state);
    }
    assert_eq!(
        state.sidebar_filter.builds, after_typing,
        "frames reuse the set"
    );
    let mut projected = filter_snapshot();
    projected.workspaces[1].label = "api-gateway".into();
    state.set_snapshot(Box::new(projected));
    sidebar_text(&mut state);
    assert_eq!(
        state.sidebar_filter.builds,
        after_typing + 1,
        "new snapshot"
    );
    assert_eq!(hit_ids(&state), ["ws_1", "ws_2"]);
    sidebar_text(&mut state);
    assert_eq!(state.sidebar_filter.builds, after_typing + 1);
}

#[test]
fn an_activity_filter_rebuilds_when_a_space_crosses_the_cutoff() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert!(
        hit_ids(&state).contains(&"ws_2".to_owned()),
        "2h idle is recent"
    );
    let builds = state.sidebar_filter.builds;
    let (clock, _) = state.sidebar_test_clock.expect("clock");
    state.sidebar_test_clock = Some((clock, NOW_MS + 23 * HOUR));
    sidebar_text(&mut state);
    assert_eq!(
        state.sidebar_filter.builds,
        builds + 1,
        "telemetry crossed 24h"
    );
    assert!(
        !hit_ids(&state).contains(&"ws_2".to_owned()),
        "25h idle is stale"
    );
}

/// Compose cost with the filter off and on, 1 and 16 spaces. Run with
/// `cargo test --release --bin kelpie sidebar_filter_compose_profile -- --ignored --nocapture`.
#[test]
#[ignore = "profile"]
fn sidebar_filter_compose_profile() {
    for count in [1usize, 16] {
        let mut projected = filter_snapshot();
        let template = projected.workspaces[1].clone();
        projected.workspaces.truncate(1);
        for number in 2..=count {
            let mut workspace = template.clone();
            workspace.workspace_id = format!("ws_{number}");
            workspace.number = number;
            workspace.label = format!("space-{number}");
            projected.workspaces.push(workspace);
        }
        for filtered in [false, true] {
            let mut state = shell_with(projected.clone());
            if filtered {
                open_filter(&mut state);
                type_text(&mut state, "space-1");
                press(&mut state, KeyCode::Enter, KeyModifiers::empty());
            }
            for _ in 0..50 {
                state.compose(110, 40).expect("frame");
            }
            let start = Instant::now();
            let frames = 2_000u32;
            for _ in 0..frames {
                state.compose(110, 40).expect("frame");
            }
            let per_frame = start.elapsed() / frames;
            eprintln!("sidebar filter profile: spaces={count} filtered={filtered} per_frame={per_frame:?}");
        }
    }
}
