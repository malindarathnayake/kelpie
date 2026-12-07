//! Fork: Settings -> filter edits `[ui] filter_agentless_stale` and `filter_stale_after`.

use super::*;

const HOUR: u64 = 60 * 60 * 1000;

fn temp_config(name: &str, content: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kelpie-filter-settings-{name}-{}-{}.toml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&path, content).unwrap();
    path
}

fn filter_state(path: &std::path::Path) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.config.local_config_path = path.to_path_buf();
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    state.open_settings_overlay();
    let mut outcome = ClientShellInput::default();
    state.select_settings_section(ClientSettingsSection::Filter, &mut outcome);
    state
}

fn frame_text(state: &mut ClientShellState, width: u16) -> String {
    let frame = state.compose(width, 40).unwrap();
    frame_rows(&frame).join("\n")
}

fn parsed(path: &std::path::Path) -> Config {
    toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn the_filter_section_shows_both_values_and_has_a_tab() {
    let path = temp_config("show", "");
    let mut state = filter_state(&path);
    let text = frame_text(&mut state, 120);
    let _ = std::fs::remove_file(&path);

    assert!(text.contains("no agent means stale  on"), "{text}");
    assert!(text.contains("stale after  24h"), "{text}");
    assert!(text.contains("1h 4h 12h 24h 3d 7d 30d"), "{text}");
    assert!(state
        .hits
        .settings_tabs
        .iter()
        .any(|(_, section)| *section == ClientSettingsSection::Filter));
    assert_eq!(
        state.hits.settings_choices.len(),
        2,
        "two rows, both clickable"
    );
}

#[test]
fn enter_on_the_first_row_turns_the_agentless_rule_off_and_on() {
    let original = "# keep me\n[ui]\nsidebar_width = 31\n";
    let path = temp_config("toggle", original);
    let mut state = filter_state(&path);

    state.handle_input_bytes(b"\r");
    let off = parsed(&path);
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.starts_with("# keep me\n[ui]\n"), "{written}");
    assert!(written.contains("sidebar_width = 31"), "{written}");
    assert!(!off.ui.filter_agentless_stale);
    assert!(!state.config.filter_agentless_stale);
    assert!(
        frame_text(&mut state, 120).contains("no agent means stale  off"),
        "the section shows the saved value"
    );

    state.handle_input_bytes(b"\r");
    let on = parsed(&path);
    let _ = std::fs::remove_file(&path);
    assert!(on.ui.filter_agentless_stale);
    assert!(state.config.filter_agentless_stale);
}

#[test]
fn enter_on_the_second_row_steps_the_cutoff_through_the_presets() {
    let path = temp_config("cutoff", "[ui]\nfilter_stale_after = \"90m\"\n");
    let mut state = filter_state(&path);
    // The section follows the config, as it does after a live reload.
    state.config.filter_stale_after_ms = 90 * 60 * 1000;
    assert!(
        frame_text(&mut state, 120).contains("stale after  90m"),
        "a value outside the presets is shown as it is"
    );
    state.move_settings_selection(1);

    let mut seen = Vec::new();
    for _ in 0..7 {
        state.handle_input_bytes(b"\r");
        seen.push(state.config.filter_stale_after_ms / HOUR);
        let shown = crate::config::format_filter_stale_after(state.config.filter_stale_after_ms);
        assert!(
            frame_text(&mut state, 120).contains(&format!("stale after  {shown}")),
            "the row shows {shown}"
        );
        assert_eq!(
            parsed(&path).ui.filter_stale_after_ms(),
            state.config.filter_stale_after_ms,
            "the file holds the value the section shows"
        );
    }
    let _ = std::fs::remove_file(&path);
    assert_eq!(
        seen,
        [4, 12, 24, 72, 168, 720, 1],
        "next longer, then back to 1h"
    );
    assert!(
        state.config.filter_agentless_stale,
        "the switch is untouched"
    );
}

#[test]
fn a_click_on_a_row_changes_it_once() {
    let path = temp_config("click", "");
    let mut state = filter_state(&path);
    frame_text(&mut state, 120);
    let (rect, _) = state.hits.settings_choices[0];
    let press = |kind| crossterm::event::MouseEvent {
        kind,
        column: rect.x + 2,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    };
    state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(press(
        MouseEventKind::Down(MouseButton::Left),
    ))]);
    state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(press(
        MouseEventKind::Up(MouseButton::Left),
    ))]);
    let saved = parsed(&path);
    let _ = std::fs::remove_file(&path);
    assert!(!saved.ui.filter_agentless_stale, "one click, one change");
    assert!(
        state.hits.overlay_primary.is_empty(),
        "no apply button to change it a second time"
    );
}
