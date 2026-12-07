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

fn activity_chips() -> Vec<FilterChip> {
    ActivityGroup::ALL
        .into_iter()
        .map(FilterChip::Activity)
        .collect()
}

fn drawn_chips(state: &ClientShellState) -> Vec<FilterChip> {
    state
        .hits
        .sidebar_filter_chips
        .iter()
        .map(|(_, chip)| *chip)
        .collect()
}

#[test]
fn closed_filter_pins_the_activity_chips_and_filters_nothing() {
    let mut state = shell_with(filter_snapshot());
    let lines = sidebar_text(&mut state);
    assert!(state
        .sidebar_filter
        .view_for(&ClientEndpointId::Local)
        .is_none());
    assert_eq!(lines[0].trim(), "spaces");
    assert_eq!(lines[1].trim(), "active recent stale");
    assert_eq!(hit_ids(&state).len(), 6);
    assert_eq!(drawn_chips(&state), activity_chips(), "no agent chips");
    assert_eq!(
        state.hits.sidebar_filter_row,
        Rect::default(),
        "no search text to click while closed"
    );
    // The chips take the spacer under the header, so the list has not moved.
    assert_eq!(
        state.hits.workspace_body.y,
        state.hits.sidebar_filter_chips[0].0.y + 1
    );
    assert_eq!(
        state.hits.workspace_body.y,
        crate::client::shell::state::WORKSPACE_HEADER_ROWS
    );
    assert_eq!(state.sidebar_filter.builds, 0, "no visible set is built");
}

#[test]
fn a_pinned_chip_filters_on_a_click_and_leaves_the_keyboard_with_the_pane() {
    let mut state = shell_with(filter_snapshot());
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Stale));
    let lines = sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_3", "ws_5"], "idle past 24h");
    assert!(lines[0].contains("hidden"), "{}", lines[0]);
    assert!(state.sidebar_filter.focus.is_none());
    assert!(!state.sidebar_filter.expanded(), "still one row");
    assert_eq!(drawn_chips(&state), activity_chips());
    let outcome = press(&mut state, KeyCode::Char('q'), KeyModifiers::empty());
    assert!(!outcome.requests.is_empty(), "the key went to the pane");
    assert_eq!(state.sidebar_filter.text_value(), "");

    // Another group replaces the first; the same chip again clears the filter.
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Active));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_6"], "working or blocked");
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Active));
    sidebar_text(&mut state);
    assert!(!state.sidebar_filter.is_active());
    assert_eq!(hit_ids(&state).len(), 6);
    assert_eq!(drawn_chips(&state), activity_chips(), "the row stays");
}

#[test]
fn opening_the_search_adds_the_text_and_agent_chips_and_esc_returns_to_the_pinned_row() {
    let mut state = shell_with(filter_snapshot());
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Stale));
    open_filter(&mut state);
    let lines = sidebar_text(&mut state);
    assert!(lines[1].trim_start().starts_with('/'), "{}", lines[1]);
    assert_ne!(state.hits.sidebar_filter_row, Rect::default());
    let chips = drawn_chips(&state);
    assert!(
        chips.contains(&FilterChip::Agent(Agent::Claude)),
        "{chips:?}"
    );
    assert!(
        state
            .sidebar_filter
            .chip_selected(FilterChip::Activity(ActivityGroup::Stale)),
        "the pinned choice carries over"
    );
    assert_eq!(
        state.hits.workspace_body.y,
        crate::client::shell::state::WORKSPACE_HEADER_ROWS + 1,
        "the open filter moves the list down by one"
    );

    press(&mut state, KeyCode::Esc, KeyModifiers::empty());
    let lines = sidebar_text(&mut state);
    assert!(!state.sidebar_filter.is_active());
    assert_eq!(lines[1].trim(), "active recent stale");
    assert_eq!(drawn_chips(&state), activity_chips());
    assert_eq!(hit_ids(&state).len(), 6);
}

#[test]
fn leaving_the_search_with_only_an_activity_chip_returns_to_the_pinned_row() {
    let mut state = shell_with(filter_snapshot());
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Stale));
    open_filter(&mut state);
    press(&mut state, KeyCode::Enter, KeyModifiers::empty());
    let lines = sidebar_text(&mut state);
    assert_eq!(lines[1].trim(), "active recent stale");
    assert_eq!(drawn_chips(&state), activity_chips());
    assert_eq!(hit_ids(&state), ["ws_1", "ws_3", "ws_5"], "still filtered");

    // Text keeps the search form open after Enter.
    open_filter(&mut state);
    type_text(&mut state, "docs");
    press(&mut state, KeyCode::Enter, KeyModifiers::empty());
    let lines = sidebar_text(&mut state);
    assert!(lines[1].contains("docs"), "{}", lines[1]);
    assert_ne!(state.hits.sidebar_filter_row, Rect::default());
}

#[test]
fn the_pinned_row_fits_a_short_list_and_the_search_form_falls_back_to_it() {
    let mut state = shell_with(filter_snapshot());
    let filter = &mut state.sidebar_filter;
    assert_eq!(filter.rows(1), 0, "no room for a space under the chips");
    assert_eq!(filter.rows(2), 1);
    filter.suppressed = true;
    assert_eq!(filter.rows(20), 0, "no expanded sidebar in this layout");
    filter.suppressed = false;

    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Stale));
    open_filter(&mut state);
    assert_eq!(state.sidebar_filter.rows(4), 2);
    assert_eq!(
        state.sidebar_filter.rows(3),
        1,
        "chips stay when the text cannot fit"
    );
    state.compose(110, 8).expect("short frame");
    assert!(
        state.sidebar_filter.focus.is_none(),
        "the undrawn text gives focus back"
    );
    state.compose(110, 8).expect("short frame");
    assert_eq!(drawn_chips(&state), activity_chips());
    assert!(state
        .sidebar_filter
        .chip_selected(FilterChip::Activity(ActivityGroup::Stale)));
}

#[test]
fn layouts_without_an_expanded_sidebar_draw_no_chips() {
    let mut state = shell_with(filter_snapshot());
    let mobile_cols = state.config.mobile_width_threshold;
    state.compose(mobile_cols, 30).expect("mobile frame");
    assert!(state.hits.sidebar_filter_chips.is_empty(), "mobile");

    // No pane surface: the machine list is drawn full width in place of the panes.
    state.pane_surface = None;
    state
        .compose(mobile_cols, 30)
        .expect("mobile frame without a surface");
    assert!(
        state.hits.sidebar_filter_chips.is_empty(),
        "mobile, no surface"
    );

    let mut state = shell_with(filter_snapshot());
    state.sidebar_collapsed = true;
    state.compose(110, 30).expect("collapsed frame");
    assert!(state.hits.sidebar_filter_chips.is_empty(), "collapsed");
    state.pane_surface = None;
    state
        .compose(110, 30)
        .expect("collapsed frame without a surface");
    assert!(
        state.hits.sidebar_filter_chips.is_empty(),
        "collapsed, no surface"
    );
}

#[test]
fn the_narrowest_sidebar_keeps_all_three_pinned_chips_clickable() {
    let state = shell_with(filter_snapshot());
    for width in [12, 17] {
        let area = Rect::new(0, 0, width, 1);
        let mut buffer = Buffer::empty(area);
        let mut hits = ShellHitMap::default();
        crate::client::shell::sidebar_filter::render_rows(
            &mut buffer,
            area,
            &state.sidebar_filter,
            &state.config,
            &mut hits,
        );
        let chips = hits
            .sidebar_filter_chips
            .iter()
            .map(|(_, chip)| *chip)
            .collect::<Vec<_>>();
        assert_eq!(chips, activity_chips(), "width {width}");
    }
}

#[test]
fn the_machines_sidebar_pins_the_chips_and_a_click_filters_every_machine() {
    let mut state = shell_with(filter_snapshot());
    let mut remote = filter_snapshot();
    remote.boot_id = "remote-boot".into();
    add_remote(&mut state, remote);
    let lines = sidebar_text(&mut state);
    assert_eq!(lines[0].trim(), "machines");
    assert_eq!(lines[1].trim(), "active recent stale");
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Active));
    sidebar_text(&mut state);
    let hits = state
        .hits
        .workspaces
        .iter()
        .map(|hit| (hit.endpoint_id.is_local(), hit.workspace_id.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        hits,
        [
            (true, "ws_1"),
            (true, "ws_6"),
            (false, "ws_1"),
            (false, "ws_6")
        ]
    );
    assert!(state.sidebar_filter.focus.is_none());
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
    assert_eq!(
        hit_ids(&state),
        ["ws_1", "ws_6"],
        "nothing idle under an hour, so only the active spaces"
    );
}

/// Blocked `erp-ui` is older than every idle space, working `billing-api` older still.
fn recent_order_snapshot() -> ClientShellSnapshot {
    let mut projected = filter_snapshot();
    projected.workspaces[0].last_activity_ms = Some(NOW_MS - 6 * HOUR);
    projected.workspaces[3].last_activity_ms = Some(NOW_MS - HOUR);
    projected.workspaces[5].last_activity_ms = Some(NOW_MS - 5 * HOUR);
    projected
}

fn dimmed(state: &ClientShellState, workspace_id: &str) -> bool {
    state
        .sidebar_filter
        .view_for(&state.active_endpoint_id)
        .expect("filter view")
        .dimmed(workspace_id)
}

#[test]
fn the_recent_chip_lists_active_spaces_first_then_the_newest() {
    let mut state = shell_with(recent_order_snapshot());
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_6", "ws_1", "ws_4", "ws_2"],
        "blocked 5h, working 6h, then idle 1h and 2h; the stale spaces stay hidden"
    );
    assert!(!dimmed(&state, "ws_6") && !dimmed(&state, "ws_1"));

    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Active));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_6"], "sidebar order");
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Stale));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_3", "ws_5"], "sidebar order");
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Stale));
    sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_1", "ws_2", "ws_3", "ws_4", "ws_5", "ws_6"],
        "no chip, sidebar order"
    );
}

#[test]
fn the_recent_order_keeps_ties_in_sidebar_order_and_follows_new_activity() {
    let mut projected = filter_snapshot();
    projected.workspaces[3].last_activity_ms = projected.workspaces[1].last_activity_ms;
    let mut state = shell_with(projected.clone());
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_6", "ws_2", "ws_4"]);

    projected.workspaces[3].last_activity_ms = Some(NOW_MS - 30 * MIN);
    state.set_snapshot(Box::new(projected.clone()));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_6", "ws_4", "ws_2"]);

    projected.workspaces[1].agent_status = AgentStatus::Working;
    projected.agents[1].agent_status = AgentStatus::Working;
    state.set_snapshot(Box::new(projected));
    sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_1", "ws_6", "ws_2", "ws_4"],
        "telemetry started working, so it joins the active rows by its 2h stamp"
    );
}

#[test]
fn the_recent_order_puts_the_dimmed_focused_space_last() {
    let mut projected = filter_snapshot();
    projected.workspaces[0].focused = false;
    projected.workspaces[2].focused = true;
    projected.focused_workspace_id = Some("ws_3".into());
    let mut state = shell_with(projected);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_6", "ws_2", "ws_4", "ws_3"]);
    assert!(dimmed(&state, "ws_3"));
}

#[test]
fn the_recent_order_moves_a_worktree_group_as_one_block() {
    let mut projected = filter_snapshot();
    let worktree = |linked: bool| ClientShellWorktree {
        key: "repo".into(),
        label: "repo".into(),
        is_linked_worktree: linked,
    };
    // Parents telemetry (2h) and docs-site (stale, kept for its members); linked
    // mobile-app (3h) and infra (30m).
    projected.workspaces[1].worktree = Some(worktree(false));
    projected.workspaces[2].worktree = Some(worktree(false));
    projected.workspaces[3].worktree = Some(worktree(true));
    projected.workspaces[4].worktree = Some(worktree(true));
    projected.workspaces[4].last_activity_ms = Some(NOW_MS - 30 * MIN);
    let mut state = shell_with(projected);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    let lines = sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_1", "ws_6", "ws_2", "ws_3", "ws_5", "ws_4"],
        "erp-ui passes the group; inside it the newer member comes first"
    );
    let row = |workspace_id: &str| {
        let hit = state
            .hits
            .workspaces
            .iter()
            .find(|hit| hit.workspace_id == workspace_id)
            .expect("drawn");
        lines[hit.rect.y as usize].clone()
    };
    assert!(row("ws_5").contains("├─"), "{}", row("ws_5"));
    assert!(row("ws_4").contains("└─"), "{}", row("ws_4"));
}

#[test]
fn a_folded_group_keeps_the_place_of_its_best_member() {
    let mut projected = filter_snapshot();
    let worktree = |linked: bool| ClientShellWorktree {
        key: "repo".into(),
        label: "repo".into(),
        is_linked_worktree: linked,
    };
    // Stale docs-site is the parent of blocked erp-ui.
    projected.workspaces[2].worktree = Some(worktree(false));
    projected.workspaces[5].worktree = Some(worktree(true));
    let mut state = shell_with(projected);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_3", "ws_6", "ws_2", "ws_4"]);
    state.collapsed_groups.insert("repo".into());
    sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_1", "ws_3", "ws_2", "ws_4"],
        "folding hides erp-ui and leaves its group where it was"
    );
}

#[test]
fn a_group_and_a_plain_space_with_the_same_stamp_keep_the_sidebar_order() {
    let mut projected = filter_snapshot();
    let worktree = |linked: bool| ClientShellWorktree {
        key: "repo".into(),
        label: "repo".into(),
        is_linked_worktree: linked,
    };
    // Sidebar order: telemetry (stale parent), mobile-app (its member), docs-site.
    projected.workspaces[1].worktree = Some(worktree(false));
    projected.workspaces[1].last_activity_ms = Some(NOW_MS - 30 * HOUR);
    projected.workspaces[2].last_activity_ms = Some(NOW_MS - 3 * HOUR);
    projected.workspaces[3].worktree = Some(worktree(true));
    projected.agents.push(agent(3, "claude", AgentStatus::Idle));
    let mut state = shell_with(projected);
    sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_1", "ws_2", "ws_4", "ws_3", "ws_5", "ws_6"]
    );
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_6", "ws_2", "ws_4", "ws_3"]);
}

#[test]
fn the_icon_only_sidebar_keeps_the_sidebar_order() {
    let mut state = shell_with(recent_order_snapshot());
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    state.sidebar_collapsed = true;
    state.compose(110, 30).expect("frame");
    assert_eq!(hit_ids(&state), ["ws_1", "ws_2", "ws_4", "ws_6"]);
    let mut outcome = ClientShellInput::default();
    state.record_binding(
        crate::input::KeybindMatch::Action(crate::input::KeybindAction::NextWorkspace),
        &mut outcome,
    );
    assert_eq!(focus_requests(&outcome), ["ws_2"], "the row below");
}

#[test]
fn next_and_previous_workspace_follow_the_recent_order() {
    let mut state = shell_with(recent_order_snapshot());
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_6", "ws_1", "ws_4", "ws_2"]);
    let mut outcome = ClientShellInput::default();
    state.record_binding(
        crate::input::KeybindMatch::Action(crate::input::KeybindAction::NextWorkspace),
        &mut outcome,
    );
    assert_eq!(focus_requests(&outcome), ["ws_4"]);
    let mut outcome = ClientShellInput::default();
    state.record_binding(
        crate::input::KeybindMatch::Action(crate::input::KeybindAction::PreviousWorkspace),
        &mut outcome,
    );
    assert_eq!(focus_requests(&outcome), ["ws_6"]);
}

#[test]
fn navigate_mode_follows_the_recent_order_on_every_machine() {
    let mut state = shell_with(recent_order_snapshot());
    let mut remote = filter_snapshot();
    remote.boot_id = "remote-boot".into();
    remote.workspaces[1].last_activity_ms = Some(NOW_MS - 4 * HOUR);
    add_remote(&mut state, remote);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    let drawn = state
        .hits
        .workspaces
        .iter()
        .map(|hit| (hit.endpoint_id.is_local(), hit.workspace_id.clone()))
        .collect::<Vec<_>>();
    let id = |workspace_id: &str| workspace_id.to_owned();
    assert_eq!(
        drawn,
        [
            (true, id("ws_6")),
            (true, id("ws_1")),
            (true, id("ws_4")),
            (true, id("ws_2")),
            (false, id("ws_1")),
            (false, id("ws_6")),
            (false, id("ws_4")),
            (false, id("ws_2")),
        ]
    );
    let mut seen = Vec::new();
    for _ in 0..drawn.len() {
        state.move_navigate_workspace(1);
        let target = state.navigate_workspace_id.as_ref().expect("target");
        seen.push((target.endpoint_id.is_local(), target.workspace_id.clone()));
    }
    let start = drawn
        .iter()
        .position(|row| *row == seen[0])
        .expect("first target is drawn");
    let expected = drawn
        .iter()
        .cycle()
        .skip(start)
        .take(drawn.len())
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(seen, expected);
}

/// Drags the first drawn row below the third and reports whether a move was requested.
fn drag_first_row_below_third(state: &mut ClientShellState) -> bool {
    sidebar_text(state);
    let first = state.hits.workspaces[0].rect;
    let third = state.hits.workspaces[2].rect;
    let mouse = |kind, rect: Rect, row| {
        RawInputEvent::Mouse(crossterm::event::MouseEvent {
            kind,
            column: rect.x + 2,
            row,
            modifiers: KeyModifiers::empty(),
        })
    };
    state.handle_raw_events(vec![mouse(
        MouseEventKind::Down(MouseButton::Left),
        first,
        first.y,
    )]);
    state.handle_raw_events(vec![mouse(
        MouseEventKind::Drag(MouseButton::Left),
        third,
        third.bottom(),
    )]);
    let release = state.handle_raw_events(vec![mouse(
        MouseEventKind::Up(MouseButton::Left),
        third,
        third.bottom(),
    )]);
    release.actions.iter().any(|action| {
        matches!(
            action,
            ClientShellAction::Endpoint { request, .. } if matches!(
                request.method,
                crate::api::schema::Method::WorkspaceMove(_)
                    | crate::api::schema::Method::WorkspaceMoveBlock(_)
            )
        )
    })
}

#[test]
fn rows_in_recent_order_take_no_drag_reorder() {
    let mut state = shell_with(recent_order_snapshot());
    assert!(
        drag_first_row_below_third(&mut state),
        "without the chip the same drag moves the space"
    );
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    assert!(
        !drag_first_row_below_third(&mut state),
        "no reordering while a filter is set, the recent order included"
    );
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
fn digits_never_switch_to_a_hidden_space() {
    // MEDIUM 4: with billing-api, mobile-app and infra visible, `2` names telemetry,
    // which the filter hides: navigate mode stays and nothing is focused.
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    type_text(&mut state, "a");
    press(&mut state, KeyCode::Enter, KeyModifiers::empty());
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_4", "ws_5"]);
    state.mode = ClientShellMode::Navigate;
    let outcome = press(&mut state, KeyCode::Char('2'), KeyModifiers::empty());
    assert!(focus_requests(&outcome).is_empty());
    assert_eq!(state.mode, ClientShellMode::Navigate);
    let mut outcome = ClientShellInput::default();
    state.record_binding(
        crate::input::KeybindMatch::Action(crate::input::KeybindAction::SwitchWorkspace(1)),
        &mut outcome,
    );
    assert!(focus_requests(&outcome).is_empty());
    // `4` names mobile-app, which is drawn.
    let outcome = press(&mut state, KeyCode::Char('4'), KeyModifiers::empty());
    assert_eq!(focus_requests(&outcome), ["ws_4"]);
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
    assert!(outcome.requests.is_empty(), "no pane input");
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
fn a_focused_chip_keeps_its_meaning_when_the_agent_list_changes() {
    // LOW 2: focus `active`, then every Claude agent leaves, so the Claude chip goes
    // away and the chips after it move left. Space still toggles `active`.
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    sidebar_text(&mut state);
    press(&mut state, KeyCode::Tab, KeyModifiers::empty());
    for _ in 0..3 {
        press(&mut state, KeyCode::Right, KeyModifiers::empty());
    }
    let mut projected = state.snapshot.as_deref().expect("snapshot").clone();
    projected
        .agents
        .retain(|agent| agent.agent.as_deref() != Some("claude"));
    state.set_snapshot(Box::new(projected));
    sidebar_text(&mut state);
    assert!(!state
        .sidebar_filter
        .chips()
        .contains(&FilterChip::Agent(Agent::Claude)));
    press(&mut state, KeyCode::Char(' '), KeyModifiers::empty());
    assert!(state
        .sidebar_filter
        .chip_selected(FilterChip::Activity(ActivityGroup::Active)));
    assert!(!state
        .sidebar_filter
        .chip_selected(FilterChip::Activity(ActivityGroup::Recent)));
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
fn an_out_of_range_filter_cutoff_is_reported_and_replaced_everywhere() {
    for (value, expected) in [("30s", 24 * HOUR), ("31d", 24 * HOUR), ("1m", MIN)] {
        let config: Config =
            toml::from_str(&format!("[ui]\nfilter_stale_after = \"{value}\"\n")).expect("config");
        let diagnostics = config.collect_diagnostics();
        let reported = diagnostics
            .iter()
            .any(|diagnostic| diagnostic.starts_with("ui.filter_stale_after must be"));
        assert_eq!(reported, expected != MIN, "{value}: {diagnostics:?}");
        assert_eq!(config.ui.filter_stale_after_ms(), expected, "{value}");
        let state = ClientShellState::new(ClientShellConfig::from_config(&config));
        assert_eq!(
            state.config.filter_stale_after_ms, expected,
            "{value}: the sidebar uses what the CLI sends"
        );
    }
    // MEDIUM 6: zero is reported and replaced like any out-of-range value; the rest of
    // the file still applies.
    for value in ["0", "\"0s\""] {
        let config: Config = toml::from_str(&format!(
            "[ui]\nfilter_stale_after = {value}\nstale_after = \"3h\"\n"
        ))
        .expect("config");
        assert_eq!(config.ui.filter_stale_after_ms(), 24 * HOUR, "{value}");
        assert_eq!(config.ui.stale_after.as_millis(), 3 * HOUR, "{value}");
        assert!(config
            .collect_diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.starts_with("ui.filter_stale_after must be")));
    }
    // `[ui] stale_after` still refuses zero.
    assert!(toml::from_str::<Config>("[ui]\nstale_after = 0\n").is_err());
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

fn remote_profile() -> crate::client::endpoint::SavedSshEndpoint {
    crate::client::endpoint::SavedSshEndpoint {
        id: crate::client::endpoint::ProfileId::parse("0123456789abcdef0123456789abcdef").unwrap(),
        label: "Build".into(),
        target: "dev@build.example".into(),
        session: "agents".into(),
        enabled: true,
    }
}

/// Adds the "Build" machine with `remote` as its snapshot.
fn add_remote(state: &mut ClientShellState, mut remote: ClientShellSnapshot) -> ClientEndpointId {
    let profile = remote_profile();
    let endpoint_id = ClientEndpointId::Ssh(profile.id.clone());
    state.set_endpoint_catalog(&[profile]);
    state.set_endpoint_status(&endpoint_id, ClientEndpointStatus::Online);
    remote.boot_id = "remote-boot".into();
    state.set_endpoint_snapshot(&endpoint_id, Box::new(remote));
    endpoint_id
}

/// The space a workspace move asked for: (local machine, workspace id).
fn moved_to(outcome: &ClientShellInput) -> Vec<(bool, String)> {
    outcome
        .actions
        .iter()
        .filter_map(|action| match action {
            ClientShellAction::Endpoint { request, .. } => match &request.method {
                Method::WorkspaceFocus(target) => Some((true, target.workspace_id.clone())),
                _ => None,
            },
            ClientShellAction::ActivateEndpoint {
                endpoint_id,
                target: Some(ClientEndpointFocusTarget::Workspace(workspace_id)),
            } => Some((endpoint_id.is_local(), workspace_id.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn a_focused_filter_takes_keys_before_navigate_and_resize_bindings() {
    for mode in [ClientShellMode::Navigate, ClientShellMode::Resize] {
        let mut state = shell_with(filter_snapshot());
        open_filter(&mut state);
        type_text(&mut state, "a");
        press(&mut state, KeyCode::Enter, KeyModifiers::empty());
        sidebar_text(&mut state);
        assert!(state.sidebar_filter.focus.is_none());
        state.mode = mode;
        let row = state.hits.sidebar_filter_row;
        click(&mut state, row);
        assert!(state.sidebar_filter.text_focused(), "{mode:?}");
        assert_ne!(state.mode, mode, "taking focus ends {mode:?} mode");
        // `X` is close_tab in navigate mode and `h` resizes in resize mode.
        for key in [KeyCode::Char('X'), KeyCode::Char('h')] {
            let outcome = press(&mut state, key, KeyModifiers::empty());
            assert!(outcome.actions.is_empty(), "{mode:?} {key:?}");
            assert!(outcome.requests.is_empty(), "{mode:?} {key:?}");
        }
        assert_eq!(state.sidebar_filter.text_value(), "aXh", "{mode:?}");
    }
}

#[test]
fn a_focused_filter_takes_the_paste_shortcut_and_pastes_before_copy_search() {
    // LOW 1: a host Ctrl+V reads the clipboard into the focused filter.
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    let mut outcome = ClientShellInput::default();
    assert!(state.handle_modal_paste_shortcut_with(
        &crate::input::TerminalKey::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
        &mut outcome,
        || Some("tele".into())
    ));
    assert_eq!(state.sidebar_filter.text_value(), "tele");
    press(&mut state, KeyCode::Enter, KeyModifiers::empty());

    // With copy mode's search prompt open, a click on the filter sends keys and pasted
    // text alike to the filter.
    let mut pane_surface = surface();
    pane_surface.panes[0].scroll = Some(crate::protocol::PaneSurfaceScrollMetrics {
        offset_from_bottom: 0,
        max_offset_from_bottom: 20,
        viewport_rows: 2,
    });
    state.set_pane_surface(pane_surface);
    sidebar_text(&mut state);
    assert!(state.enter_copy_mode(&mut ClientShellInput::default()));
    state.copy_mode.as_mut().unwrap().search_prompt = Some(ClientCopySearchPrompt {
        direction: crate::api::schema::PaneCopySearchDirection::Forward,
        query: "original".into(),
    });
    sidebar_text(&mut state);
    let row = state.hits.sidebar_filter_row;
    click(&mut state, row);
    assert!(state.sidebar_filter.text_focused());
    type_text(&mut state, "m");
    state.handle_raw_events(vec![RawInputEvent::Paste("etry".into())]);
    assert_eq!(state.sidebar_filter.text_value(), "telemetry");
    assert_eq!(
        state
            .copy_mode
            .as_ref()
            .unwrap()
            .search_prompt
            .as_ref()
            .unwrap()
            .query,
        "original".into()
    );
}

#[test]
fn a_focused_filter_is_never_a_clipboard_image_or_file_drop_target() {
    let mut state = shell_with(filter_snapshot());
    assert!(
        state.clipboard_image_target().is_some(),
        "the pane, unfocused"
    );
    open_filter(&mut state);
    assert_eq!(state.clipboard_image_target(), None);
    press(&mut state, KeyCode::Esc, KeyModifiers::empty());
    assert!(state.clipboard_image_target().is_some());
}

#[test]
fn a_filter_that_cannot_be_drawn_gives_focus_back() {
    // Mobile width: the sidebar is gone, so typing reaches the pane.
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    sidebar_text(&mut state);
    let mobile_cols = state.config.mobile_width_threshold;
    state.compose(mobile_cols, 30).expect("mobile frame");
    let outcome = press(&mut state, KeyCode::Char('q'), KeyModifiers::empty());
    assert!(state.sidebar_filter.focus.is_none());
    assert!(!outcome.requests.is_empty(), "the key went to the pane");
    assert_eq!(state.sidebar_filter.text_value(), "");

    // A space list too short for the row: the frame cannot draw it.
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    state.compose(110, 8).expect("short frame");
    assert_eq!(state.hits.sidebar_filter_row, Rect::default());
    assert!(state.sidebar_filter.focus.is_none());
    let outcome = press(&mut state, KeyCode::Char('q'), KeyModifiers::empty());
    assert!(!outcome.requests.is_empty(), "the key went to the pane");

    // A collapsed sidebar has no row either.
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    state.sidebar_collapsed = true;
    let outcome = press(&mut state, KeyCode::Char('q'), KeyModifiers::empty());
    assert!(state.sidebar_filter.focus.is_none());
    assert!(!outcome.requests.is_empty(), "the key went to the pane");
}

#[test]
fn esc_to_reset_is_offered_only_while_the_row_has_focus() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    type_text(&mut state, "zzz");
    let text = sidebar_text(&mut state).join("\n");
    assert!(text.contains("esc to reset"), "{text}");
    press(&mut state, KeyCode::Enter, KeyModifiers::empty());
    let text = sidebar_text(&mut state).join("\n");
    assert!(text.contains("no matching spaces"), "{text}");
    assert!(
        !text.contains("esc"),
        "esc would reach the pane now:\n{text}"
    );
    assert!(
        text.contains("reset"),
        "the header link still resets:\n{text}"
    );
}

#[test]
fn a_pane_patch_keeps_the_caret_in_the_focused_filter() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    let frame = state.compose(110, 30).expect("frame");
    let caret = frame.cursor.clone().expect("filter caret");
    assert_eq!(caret.y, state.hits.sidebar_filter_row.y);
    let mut pane = surface().panes[0].clone();
    pane.content_revision = 2;
    let patch = crate::protocol::PaneSurfacePatch {
        boot_id: "boot-1".into(),
        projection_revision: 1,
        base_surface_revision: 1,
        surface_revision: 2,
        rows: vec![crate::protocol::PaneSurfacePatchRow {
            x: 0,
            y: 0,
            cells: vec![
                crate::protocol::CellData {
                    symbol: "N".into(),
                    fg: 0,
                    bg: 0,
                    modifier: 0,
                    skip: false,
                    hyperlink: None,
                };
                4
            ],
        }],
        panes: vec![pane],
        cursor: Some(crate::protocol::CursorState {
            x: 2,
            y: 0,
            visible: true,
            shape: 2,
        }),
    };
    let ClientPaneSurfacePatchOutcome::Applied(Some(patch)) = state.apply_pane_surface_patch(patch)
    else {
        panic!("expected the fast patch path");
    };
    assert_eq!(patch.cursor, Some(caret), "the caret stays in the filter");
}

#[test]
fn the_repaint_timer_wakes_when_a_space_crosses_the_filter_cutoff() {
    // One space idle 30 h: its label reads "1d" until 48 h, but a 36 h activity
    // filter must drop it from "recent" after 6 h.
    let mut projected = filter_snapshot();
    projected.workspaces = vec![ws(3, "docs-site", AgentStatus::Idle, 30 * HOUR)];
    // An agent pane, so the cutoff (not the agentless rule) decides.
    projected.agents = vec![agent(3, "claude", AgentStatus::Idle)];
    let mut state = shell_with(projected);
    state.config.filter_stale_after_ms = 36 * HOUR;
    open_filter(&mut state);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_3"]);
    let (start, _) = state.sidebar_test_clock.expect("clock");
    state.sidebar_label_deadline = None;
    state.tick_sidebar_activity(start);
    let due = start + std::time::Duration::from_millis(6 * HOUR + 1);
    assert_eq!(state.sidebar_label_deadline, Some(due));
    state.sidebar_test_clock = Some((start, NOW_MS + 6 * HOUR + 1));
    assert!(state.tick_sidebar_activity(due), "repaint at the cutoff");
    sidebar_text(&mut state);
    assert!(hit_ids(&state).is_empty(), "docs-site is stale now");
}

/// Two quiet spaces touched a minute ago: one runs an idle agent, one is a plain shell.
fn agent_and_shell_snapshot() -> ClientShellSnapshot {
    let mut projected = filter_snapshot();
    projected.workspaces = vec![
        ws(1, "with-agent", AgentStatus::Idle, MIN),
        ws(2, "plain-shell", AgentStatus::Idle, MIN),
    ];
    projected.agents = vec![agent(1, "claude", AgentStatus::Idle)];
    projected
}

#[test]
fn a_space_without_an_agent_is_stale_at_once_and_recent_when_the_rule_is_off() {
    let mut state = shell_with(agent_and_shell_snapshot());
    assert!(state.config.filter_agentless_stale, "on by default");
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Stale));
    sidebar_text(&mut state);
    // The focused space stays as a dimmed row, so check what the filter hides.
    let hidden = |state: &ClientShellState| {
        let mut hidden = state
            .sidebar_filter_hidden_ids_for_test()
            .into_iter()
            .collect::<Vec<_>>();
        hidden.sort();
        hidden
    };
    assert!(hit_ids(&state).contains(&"ws_2".to_string()));
    assert!(!hidden(&state).contains(&"ws_2".to_string()));

    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Recent));
    sidebar_text(&mut state);
    assert_eq!(hidden(&state), ["ws_2"], "the plain shell is not recent");

    // Turning the rule off in settings rebuilds the cached view with no other change.
    state.config.filter_agentless_stale = false;
    sidebar_text(&mut state);
    assert!(
        hidden(&state).is_empty(),
        "both were touched a minute ago, so both are recent by time alone"
    );
}

#[test]
fn an_agentless_space_sets_no_cutoff_wakeup() {
    let mut projected = agent_and_shell_snapshot();
    projected.workspaces.remove(0);
    projected.agents.clear();
    projected.focused_workspace_id = Some("ws_2".into());
    let mut state = shell_with(projected);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Stale));
    sidebar_text(&mut state);
    assert_eq!(state.sidebar_filter_valid_until_for_test(), None);

    state.config.filter_agentless_stale = false;
    sidebar_text(&mut state);
    assert_eq!(
        state.sidebar_filter_valid_until_for_test(),
        Some(NOW_MS - MIN + 24 * HOUR + 1),
        "by time alone it crosses the cutoff in a day"
    );
}

#[test]
fn a_preview_the_filter_hides_cannot_be_accepted() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    sidebar_text(&mut state);
    click_chip(&mut state, FilterChip::Activity(ActivityGroup::Active));
    state.sidebar_filter.focus = None;
    sidebar_text(&mut state);
    assert_eq!(hit_ids(&state), ["ws_1", "ws_6"]);
    state.mode = ClientShellMode::Navigate;
    state.move_navigate_workspace(1);
    state.move_navigate_workspace(1);
    assert_eq!(
        state
            .navigate_workspace_id
            .as_ref()
            .map(|target| target.workspace_id.as_str()),
        Some("ws_6")
    );
    // erp-ui's blocked agent finishes: it leaves the "active" set.
    let mut projected = state.snapshot.as_deref().expect("snapshot").clone();
    projected.workspaces[5].agent_status = AgentStatus::Idle;
    projected.agents[4].agent_status = AgentStatus::Idle;
    state.set_snapshot(Box::new(projected));
    let outcome = press(&mut state, KeyCode::Enter, KeyModifiers::empty());
    assert!(
        focus_requests(&outcome).is_empty(),
        "hidden erp-ui is not focused"
    );
    assert!(state.workspace_preview_action_blocked());
}

#[test]
fn federated_next_and_previous_walk_the_drawn_rows() {
    let mut state = shell_with(filter_snapshot());
    let mut remote = filter_snapshot();
    let worktree = |linked: bool| ClientShellWorktree {
        key: "repo".into(),
        label: "repo".into(),
        is_linked_worktree: linked,
    };
    remote.workspaces[1].worktree = Some(worktree(false));
    remote.workspaces[3].worktree = Some(worktree(true));
    let endpoint_id = add_remote(&mut state, remote);
    state
        .remote_collapsed_groups
        .insert(endpoint_id.clone(), HashSet::from(["repo".to_owned()]));
    open_filter(&mut state);
    type_text(&mut state, "mobile");
    press(&mut state, KeyCode::Enter, KeyModifiers::empty());
    sidebar_text(&mut state);
    let drawn = state
        .hits
        .workspaces
        .iter()
        .map(|hit| (hit.endpoint_id.is_local(), hit.workspace_id.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        drawn,
        [
            (true, "ws_1".to_owned()),
            (true, "ws_4".to_owned()),
            (false, "ws_2".to_owned()),
        ],
        "the remote match sits in a collapsed group under its parent"
    );
    let step = |state: &mut ClientShellState, action| {
        let mut outcome = ClientShellInput::default();
        state.record_binding(crate::input::KeybindMatch::Action(action), &mut outcome);
        moved_to(&outcome)
    };
    use crate::input::KeybindAction::{NextWorkspace, PreviousWorkspace};
    assert_eq!(step(&mut state, NextWorkspace), [(true, "ws_4".to_owned())]);
    assert_eq!(
        step(&mut state, PreviousWorkspace),
        [(false, "ws_2".to_owned())],
        "the last drawn row, not the folded child"
    );
    state.collapsed_endpoints.insert(endpoint_id);
    sidebar_text(&mut state);
    assert_eq!(
        step(&mut state, PreviousWorkspace),
        [(true, "ws_4".to_owned())],
        "a collapsed machine has no rows"
    );
}

#[test]
fn primaries_that_only_share_a_repository_are_counted_apart() {
    let mut projected = filter_snapshot();
    let primary = ClientShellWorktree {
        key: "repo".into(),
        label: "repo".into(),
        is_linked_worktree: false,
    };
    projected.workspaces[1].worktree = Some(primary.clone());
    projected.workspaces[2].worktree = Some(primary);
    let mut state = shell_with(projected);
    open_filter(&mut state);
    type_text(&mut state, "telemetry");
    let lines = sidebar_text(&mut state);
    assert_eq!(
        hit_ids(&state),
        ["ws_1", "ws_2"],
        "docs-site is not a parent"
    );
    assert!(lines[0].contains("4 hidden"), "{}", lines[0]);
}

#[test]
fn go_to_matches_words_across_a_space_name_and_branch() {
    let mut projected = filter_snapshot();
    projected.workspaces[0].label = "billing".into();
    projected.workspaces[0].branch = Some("feature/api".into());
    let mut state = shell_with(projected);
    state.overlay = Some(ClientShellOverlay::Navigator(ClientNavigatorOverlay {
        query: Default::default(),
        search_focused: true,
        selected: None,
        scroll: 0,
        filter: None,
    }));
    state.handle_raw_events(vec![RawInputEvent::Paste("billing api".into())]);
    let Some(ClientShellOverlay::Navigator(navigator)) = state.overlay.as_ref() else {
        panic!("navigator");
    };
    let rows =
        render::client_navigator_rows(&state.endpoints, &state.active_endpoint_id, navigator);
    assert!(
        rows.iter().any(|row| matches!(
            &row.target,
            ClientNavigatorTarget::Workspace { workspace_id, .. } if workspace_id == "ws_1"
        )),
        "billing (name) + api (branch), as in the sidebar"
    );

    // The field keeps no more than the search reads.
    state.handle_raw_events(vec![RawInputEvent::Paste("x".repeat(400))]);
    let Some(ClientShellOverlay::Navigator(navigator)) = state.overlay.as_ref() else {
        panic!("navigator");
    };
    assert_eq!(
        navigator.query.len(),
        crate::workspace_filter::MAX_TEXT_BYTES
    );
}

#[test]
fn the_sidebar_filter_field_stops_at_the_byte_limit() {
    let mut state = shell_with(filter_snapshot());
    open_filter(&mut state);
    state.handle_raw_events(vec![RawInputEvent::Paste("y".repeat(300))]);
    assert_eq!(
        state.sidebar_filter.text_value().len(),
        crate::workspace_filter::MAX_TEXT_BYTES
    );
}

/// A surface with `count` one-row panes in tab_1, each with output, so a frame
/// blits populated panes.
fn populated_surface(count: u16) -> PaneSurfaceFrame {
    let lines = (0..count)
        .map(|index| format!("pane {index:02} output line"))
        .collect::<Vec<_>>();
    let buffer = Buffer::with_lines(lines.iter().map(String::as_str));
    let width = buffer.area.width;
    let mut frame = surface();
    frame.frame = FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, None, &[]);
    frame.panes = (0..count)
        .map(|index| {
            let mut pane = surface().panes[0].clone();
            pane.pane_id = format!("pane_{}", index + 1);
            pane.focused = index == 0;
            let rect = SurfaceRect {
                x: 0,
                y: index,
                width,
                height: 1,
            };
            pane.rect = rect;
            pane.inner_rect = rect;
            pane
        })
        .collect();
    frame
}

/// Compose cost with the filter off and on: 1 and 16 spaces on one machine, then two
/// machines with 1 and 15 populated panes. Run with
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

    // Federated: two machines of 16 spaces each, 1 or 15 populated panes in the
    // focused tab, filter off and on.
    for panes in [1u16, 15] {
        let mut projected = filter_snapshot();
        let template = projected.workspaces[1].clone();
        projected.workspaces.truncate(1);
        for number in 2..=16 {
            let mut workspace = template.clone();
            workspace.workspace_id = format!("ws_{number}");
            workspace.number = number;
            workspace.label = format!("space-{number}");
            projected.workspaces.push(workspace);
        }
        let pane_template = projected.panes[0].clone();
        projected.panes = (1..=panes)
            .map(|index| {
                let mut pane = pane_template.clone();
                pane.pane_id = format!("pane_{index}");
                pane.focused = index == 1;
                pane
            })
            .collect();
        projected.agents = (1..=usize::from(panes))
            .map(|index| {
                let mut agent = agent(1, "claude", AgentStatus::Working);
                agent.pane_id = format!("pane_{index}");
                agent
            })
            .collect();
        for filtered in [false, true] {
            let mut state = shell_with(projected.clone());
            state.set_pane_surface(populated_surface(panes));
            add_remote(&mut state, projected.clone());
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
            eprintln!("sidebar filter profile: federated panes={panes} filtered={filtered} per_frame={per_frame:?}");
        }
    }
}
