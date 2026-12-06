use super::*;
use crate::config::{AgentGlyphMode, StatusIndicatorStyle};

/// Approved glyph and ASCII fallback per kept agent (spec 0.3.5 item 2).
const APPROVED: [(&str, &str, &str); 15] = [
    ("claude", "✻", "*"),
    ("codex", "⌬", "x"),
    ("agy", "↥", "^"),
    ("cursor", "⌖", ">"),
    ("grok", "⊘", "/"),
    ("copilot", "⍟", "@"),
    ("opencode", "⌗", "#"),
    ("gemini", "✦", "+"),
    ("pi", "π", "p"),
    ("hermes", "☿", "h"),
    ("amp", "∿", "~"),
    ("cline", "⌇", "|"),
    ("kiro", "⟡", "k"),
    ("qwen", "ℚ", "q"),
    ("muse", "ℳ", "m"),
];

fn labelled_agent(
    pane_id: &str,
    workspace_id: &str,
    label: Option<&str>,
    status: AgentStatus,
) -> ClientShellAgent {
    ClientShellAgent {
        pane_id: pane_id.into(),
        workspace_id: workspace_id.into(),
        tab_id: format!("{workspace_id}_tab"),
        name: None,
        display_agent: None,
        agent: label.map(str::to_owned),
        title: None,
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: status,
        state_change_seq: 1,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: false,
    }
}

/// One space per kept agent, named `space-<label>`, plus `space-aider` (a
/// self-reported label), `space-droid` (retired) and `space-none` (no agent).
fn glyph_snapshot(status: AgentStatus) -> ClientShellSnapshot {
    let mut snapshot = snapshot();
    let template = snapshot.workspaces[0].clone();
    snapshot.workspaces.clear();
    let labels = APPROVED
        .iter()
        .map(|(label, _, _)| *label)
        .chain(["aider", "droid", "none"]);
    for (index, label) in labels.enumerate() {
        let workspace_id = if index == 0 {
            "ws_1".to_owned()
        } else {
            format!("ws_{label}")
        };
        let mut workspace = template.clone();
        workspace.workspace_id = workspace_id.clone();
        workspace.label = format!("space-{label}");
        workspace.number = index + 1;
        workspace.focused = index == 0;
        workspace.branch = None;
        workspace.agent_status = status;
        snapshot.workspaces.push(workspace);
        if label != "none" {
            snapshot.agents.push(labelled_agent(
                &format!("pane_{label}"),
                &workspace_id,
                Some(label),
                status,
            ));
        }
    }
    snapshot
}

fn config_with(glyphs: AgentGlyphMode, indicators: StatusIndicatorStyle) -> Config {
    let mut config = Config::default();
    config.ui.sidebar.agent_glyphs = glyphs;
    config.ui.status_indicators = indicators;
    config
}

fn frame_lines(state: &mut ClientShellState, width: u16, height: u16) -> Vec<String> {
    let frame = state.compose(width, height).expect("composed frame");
    frame
        .cells
        .chunks(frame.width as usize)
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol.as_str())
                .collect::<String>()
        })
        .collect()
}

fn shell(config: &Config, snapshot: ClientShellSnapshot) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(config));
    state.set_snapshot(Box::new(snapshot));
    state.set_pane_surface(surface());
    state
}

/// The first (space-panel) line that shows `name`, and the column where it starts.
fn name_column(lines: &[String], name: &str) -> (String, usize) {
    lines
        .iter()
        .find_map(|line| {
            let byte = line.find(name)?;
            Some((line.clone(), line[..byte].chars().count()))
        })
        .unwrap_or_else(|| panic!("{name} missing from frame:\n{}", lines.join("\n")))
}

#[test]
fn expanded_sidebar_draws_each_agent_glyph_after_the_status_dot() {
    for (mode, column) in [(AgentGlyphMode::Unicode, 1), (AgentGlyphMode::Ascii, 2)] {
        let config = config_with(mode, StatusIndicatorStyle::Agents);
        let mut state = shell(&config, glyph_snapshot(AgentStatus::Idle));
        let lines = frame_lines(&mut state, 106, 90);
        let text = lines.join("\n");
        for entry in APPROVED {
            let glyph = [entry.1, entry.2][column - 1];
            let name = format!("space-{}", entry.0);
            let (line, _) = name_column(&lines, &name);
            assert!(
                line.contains(&format!("○ {glyph} {name}")),
                "{mode:?}: space row for {name} must read `○ {glyph} {name}`:\n{text}"
            );
            let agent_rows = lines
                .iter()
                .filter(|line| line.contains(&format!("○ {glyph} {name}")))
                .count();
            assert_eq!(
                agent_rows, 2,
                "{mode:?}: the space row and the agent row both carry {glyph}:\n{text}"
            );
        }
        for unknown in ["aider", "droid"] {
            let name = format!("space-{unknown}");
            let (line, _) = name_column(&lines, &name);
            assert!(
                line.contains(&format!("○   {name}")),
                "{mode:?}: {unknown} gets a blank cell:\n{text}"
            );
        }
    }
}

#[test]
fn agent_glyphs_off_restores_the_v021_rows() {
    let config = config_with(AgentGlyphMode::Off, StatusIndicatorStyle::Agents);
    let mut state = shell(&config, glyph_snapshot(AgentStatus::Idle));
    let lines = frame_lines(&mut state, 106, 90);
    let text = lines.join("\n");
    for (label, mark) in [
        ("claude", "✻"),
        ("codex", "◎"),
        ("cursor", "⬢"),
        ("pi", "π"),
        ("agy", "○"),
        ("hermes", "○"),
        ("aider", "○"),
        ("none", "○"),
    ] {
        let name = format!("space-{label}");
        let (line, _) = name_column(&lines, &name);
        assert!(
            line.contains(&format!(" {mark} {name}")),
            "off keeps the v0.2.1 mark `{mark}` directly before {name}:\n{text}"
        );
    }
    for (_, glyph, _) in APPROVED.iter().filter(|(label, _, _)| {
        !matches!(*label, "claude" | "pi") // v0.2.1 marks share these two glyphs
    }) {
        assert!(!text.contains(glyph), "off draws no {glyph}:\n{text}");
    }
}

#[test]
fn unknown_and_missing_agents_keep_names_aligned_with_known_agents() {
    let config = Config::default();
    let mut state = shell(&config, glyph_snapshot(AgentStatus::Idle));
    let lines = frame_lines(&mut state, 106, 90);
    let (_, known) = name_column(&lines, "space-claude");
    for name in [
        "space-codex",
        "space-aider",
        "space-droid",
        "space-none",
        "space-muse",
    ] {
        let (_, column) = name_column(&lines, name);
        assert_eq!(
            column,
            known,
            "{name} starts in the same column:\n{}",
            lines.join("\n")
        );
    }
}

#[test]
fn agent_mark_style_draws_a_status_dot_while_glyphs_are_on() {
    let config = config_with(AgentGlyphMode::Unicode, StatusIndicatorStyle::Agents);
    let mut state = shell(&config, glyph_snapshot(AgentStatus::Working));
    let lines = frame_lines(&mut state, 106, 90);
    let text = lines.join("\n");
    let (line, _) = name_column(&lines, "space-claude");
    assert!(line.contains("● ✻ space-claude"), "frame:\n{text}");
    assert!(!line.contains("✻ ✻"), "no second mark:\n{text}");
    let (line, _) = name_column(&lines, "space-codex");
    assert!(line.contains("● ⌬ space-codex"), "frame:\n{text}");
    assert!(
        !text.contains('◎'),
        "the v0.2.1 codex mark is gone:\n{text}"
    );

    for (style, dot) in [
        (StatusIndicatorStyle::AgentShapes, "●"),
        (StatusIndicatorStyle::AgentLetters, "●"),
        (StatusIndicatorStyle::Symbols, "◐"),
    ] {
        let config = config_with(AgentGlyphMode::Unicode, style);
        let mut state = shell(&config, glyph_snapshot(AgentStatus::Working));
        let lines = frame_lines(&mut state, 106, 90);
        let (line, _) = name_column(&lines, "space-claude");
        assert!(
            line.contains(&format!("{dot} ✻ space-claude")),
            "{style:?}:\n{}",
            lines.join("\n")
        );
    }
}

#[test]
fn collapsed_sidebar_keeps_the_agent_mark_whatever_the_glyph_mode() {
    // The rail has no room for a glyph column, so it keeps the v0.2.1 agent mark.
    for (mode, mark) in [
        (AgentGlyphMode::Unicode, "✻"),
        (AgentGlyphMode::Ascii, "✻"),
        (AgentGlyphMode::Off, "✻"),
    ] {
        let config = config_with(mode, StatusIndicatorStyle::Agents);
        let mut state = shell(&config, glyph_snapshot(AgentStatus::Working));
        state.sidebar_collapsed = true;
        let lines = frame_lines(&mut state, 106, 40);
        let rail = lines
            .iter()
            .map(|line| line.chars().take(3).collect::<String>())
            .collect::<Vec<_>>();
        assert_eq!(rail[0], format!("1 {mark}"), "{mode:?}: {rail:?}");
        assert_eq!(rail[1], "2 ◎", "{mode:?}: {rail:?}");
    }
}

#[test]
fn federated_sidebar_draws_glyphs_for_each_machine() {
    let mut state = shell(&Config::default(), snapshot());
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
    let mut remote = snapshot();
    remote.boot_id = "remote-boot".into();
    remote.workspaces[0].label = "remote-space".into();
    remote.agents = vec![labelled_agent(
        "pane_1",
        "ws_1",
        Some("codex"),
        AgentStatus::Idle,
    )];
    state.set_endpoint_snapshot(&endpoint_id, Box::new(remote));

    let lines = frame_lines(&mut state, 100, 28);
    let text = lines.join("\n");
    assert!(text.contains("○ ⌬ remote-space"), "space row:\n{text}");
    assert!(
        text.contains("○ ⌬ Build · remote-space"),
        "agent row:\n{text}"
    );
    assert!(
        text.contains("○   client-shell"),
        "local space without an agent keeps a blank cell:\n{text}"
    );

    state.sidebar_collapsed = true;
    let lines = frame_lines(&mut state, 100, 28);
    assert!(
        !lines.join("\n").contains('⌬'),
        "the collapsed rail has no glyph column:\n{}",
        lines.join("\n")
    );
    assert!(
        lines.join("\n").contains('◎'),
        "the collapsed rail keeps the agent mark:\n{}",
        lines.join("\n")
    );
}

fn open_mobile_switcher(state: &mut ClientShellState, width: u16) -> Vec<String> {
    state.compose(width, 30).expect("mobile header");
    let switch = state.hits.mobile_switch;
    state.handle_raw_events(vec![RawInputEvent::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: switch.x,
        row: switch.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert_eq!(state.mode, ClientShellMode::Navigate);
    frame_lines(state, width, 30)
}

fn mobile_snapshot() -> ClientShellSnapshot {
    let mut snapshot = snapshot();
    let mut second = snapshot.workspaces[0].clone();
    snapshot.workspaces[0].label = "space-agy".into();
    second.workspace_id = "ws_2".into();
    second.label = "space-hermes".into();
    second.number = 2;
    second.focused = false;
    snapshot.workspaces.push(second);
    snapshot.agents = vec![
        labelled_agent("pane_1", "ws_1", Some("agy"), AgentStatus::Blocked),
        labelled_agent("pane_2", "ws_2", Some("hermes"), AgentStatus::Idle),
    ];
    snapshot.workspaces[0].agent_status = AgentStatus::Blocked;
    snapshot
}

#[test]
fn mobile_agent_rows_carry_glyphs_and_the_count_row_does_not() {
    let mut on = shell(&Config::default(), mobile_snapshot());
    let header_on = frame_lines(&mut on, 44, 30);
    let lines = open_mobile_switcher(&mut on, 44);
    let text = lines.join("\n");
    assert!(text.contains("● ↥ Local · space-agy"), "frame:\n{text}");
    assert!(text.contains("○ ☿ Local · space-hermes"), "frame:\n{text}");

    let off_config = config_with(AgentGlyphMode::Off, StatusIndicatorStyle::Agents);
    let mut off = shell(&off_config, mobile_snapshot());
    let header_off = frame_lines(&mut off, 44, 30);
    assert_eq!(
        header_on[1], header_off[1],
        "the agent count row does not change with glyphs"
    );
    assert!(!header_on[1].contains('↥') && !header_on[1].contains('☿'));
    let text = open_mobile_switcher(&mut off, 44).join("\n");
    assert!(text.contains("● Local · space-agy"), "frame:\n{text}");
    assert!(!text.contains('↥'), "frame:\n{text}");
}

#[test]
fn mobile_agent_rows_drop_the_glyph_first_when_narrow() {
    let mut state = shell(&Config::default(), mobile_snapshot());
    let text = open_mobile_switcher(&mut state, 14).join("\n");
    assert!(!text.contains('↥'), "frame:\n{text}");
    assert!(
        text.contains("● Local"),
        "the title keeps its room:\n{text}"
    );
}

#[test]
fn live_reload_switches_glyph_mode_on_the_next_frame() {
    let mut state = shell(&Config::default(), glyph_snapshot(AgentStatus::Idle));
    assert!(frame_lines(&mut state, 106, 90)
        .join("\n")
        .contains("○ ⌬ space-codex"));

    for (mode, expected) in [
        (AgentGlyphMode::Ascii, "○ x space-codex"),
        (AgentGlyphMode::Off, "◎ space-codex"),
        (AgentGlyphMode::Unicode, "○ ⌬ space-codex"),
    ] {
        let mut next = Config::default();
        next.ui.sidebar.agent_glyphs = mode;
        let diagnostics = state.config.apply_live_config(&next, &[], &[]);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let text = frame_lines(&mut state, 106, 90).join("\n");
        assert!(text.contains(expected), "{mode:?}:\n{text}");
    }

    let invalid: Config =
        toml::from_str("[ui.sidebar]\nagent_glyphs = \"emoji\"\n").expect("lenient value");
    let diagnostics = state.config.apply_live_config(&invalid, &[], &[]);
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.contains("ui.sidebar.agent_glyphs must be unicode")),
        "{diagnostics:?}"
    );
    assert_eq!(state.config.agent_glyphs, AgentGlyphMode::Unicode);
}

#[test]
fn settings_glyph_section_lists_the_three_modes_and_marks_the_current_one() {
    let config = config_with(AgentGlyphMode::Ascii, StatusIndicatorStyle::Agents);
    let mut state = shell(&config, snapshot());
    state.open_settings_overlay();
    let mut outcome = ClientShellInput::default();
    state.select_settings_section(ClientSettingsSection::Glyphs, &mut outcome);
    let Some(ClientShellOverlay::Settings(settings)) = state.overlay.as_ref() else {
        panic!("settings overlay");
    };
    assert_eq!(settings.selected, 1, "ascii is selected");
    let text = frame_lines(&mut state, 106, 40).join("\n");
    for row in ["agent glyphs", "unicode  ✻ ⌬ ↥ ⌖", "ascii  * x ^ >", "off"] {
        assert!(text.contains(row), "missing {row}:\n{text}");
    }
}
