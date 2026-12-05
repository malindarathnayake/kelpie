//! Fork: settings › system (spec 0.3.5 §5, unit S8).

use super::system_meter::{click, interest, ip, system_state, update};
use super::*;
use crate::protocol::system_stats::SystemStatsInterest;
use crate::system_stats::model::PaneStats;

const IP: &str = "203.0.113.7";

fn detail(revision: u64) -> crate::protocol::system_stats::SystemStatsUpdate {
    let mut update = update(revision, 23.4);
    update.report.panes = vec![PaneStats {
        pane_id: "pane_1".into(),
        cpu_percent: Some(10.0),
        rss_bytes: Some(700 << 20),
        processes: 2,
        partial: false,
    }];
    update
}

fn temp_config(name: &str, content: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kelpie-system-panel-{name}-{}-{}.toml",
        std::process::id(),
        crate::supervisor::now_ms()
    ));
    std::fs::write(&path, content).unwrap();
    path
}

fn open_panel(state: &mut ClientShellState) {
    state.receive_system_stats(&ClientEndpointId::Local, update(1, 23.4));
    state.compose(160, 40).unwrap();
    let meter = state.hits.system_meter;
    click(state, meter);
    assert!(state.system_panel_open());
}

#[test]
fn opening_asks_for_detail_and_closing_drops_back_to_summary() {
    let mut state = system_state(1);
    let summary = state.system_subscription_changes();
    assert_eq!(interest(&summary), Some(SystemStatsInterest::Summary));

    open_panel(&mut state);
    let open = state.system_subscription_changes();
    assert_eq!(interest(&open), Some(SystemStatsInterest::Detail));
    assert!(state.system_subscription_changes().is_empty(), "sent once");

    // Pane rows and the address show in the panel; a report repaints it even
    // when the tab bar figures did not change.
    assert!(state.receive_system_ip(&ClientEndpointId::Local, ip(1, Some(IP))));
    assert!(state.receive_system_stats(&ClientEndpointId::Local, detail(2)));
    let text = frame_rows(&state.compose(160, 40).unwrap()).join("\n");
    assert!(text.contains("system meter"), "{text}");
    assert!(text.contains("pane_1 repo"), "{text}");
    assert!(text.contains("700.0 MiB"), "{text}");
    assert!(text.contains(&format!("public ip  {IP}")), "{text}");

    state.overlay = None;
    let closed = state.system_subscription_changes();
    assert_eq!(interest(&closed), Some(SystemStatsInterest::Summary));
}

#[test]
fn the_panel_keeps_the_ip_feed_while_the_tab_bar_meter_is_off() {
    let mut state = system_state(1);
    state.config.system_tab_bar = false;
    let off = state.system_subscription_changes();
    assert_eq!(interest(&off), Some(SystemStatsInterest::Off));
    state.open_settings_overlay();
    let mut outcome = ClientShellInput::default();
    state.select_settings_section(ClientSettingsSection::System, &mut outcome);
    let open = state.system_subscription_changes();
    assert_eq!(interest(&open), Some(SystemStatsInterest::Detail));
    assert!(state.receive_system_ip(&ClientEndpointId::Local, ip(1, Some(IP))));
    // Another section drops the panel's copy; closing drops the store's.
    state.compose(160, 40).unwrap();
    state.select_settings_section(ClientSettingsSection::Theme, &mut outcome);
    state.compose(160, 40).unwrap();
    match &state.overlay {
        Some(ClientShellOverlay::Settings(settings)) => assert!(settings.system.ip.is_none()),
        _ => panic!("settings expected"),
    }
    state.overlay = None;
    state.system_subscription_changes();
    state.compose(160, 40).unwrap();
    assert!(
        state.system.ip(&ClientEndpointId::Local).is_none(),
        "dropped on close"
    );
}

#[test]
fn enter_toggles_this_machines_switches_only() {
    let original = "# keep me\n[system]\nenabled = true\n";
    let path = temp_config("toggle", original);
    let mut state = system_state(1);
    state.config.local_config_path = path.clone();
    state.config.system_enabled = true;
    open_panel(&mut state);
    state.compose(160, 40).unwrap();

    // Row 2: public ip.
    state.handle_input_bytes(b"j");
    state.handle_input_bytes(b"\r");
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(
        written.starts_with("# keep me\n[system]\nenabled = true"),
        "{written}"
    );
    assert!(written.contains("public_ip = true"), "{written}");

    // Row 1: the meter. (The reload inside a save reads this machine's real
    // config in tests, so restate the switch the test file holds.)
    state.config.system_enabled = true;
    state.handle_input_bytes(b"k");
    state.handle_input_bytes(b"\r");
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains("enabled = false"), "{written}");

    // A remote endpoint is read-only: nothing is written (a write would
    // flip `enabled = false` to true).
    let original = "# keep me
[system]
enabled = false
";
    let remote_path = temp_config("remote", original);
    let mut remote = system_state(1);
    remote.config.local_config_path = remote_path.clone();
    remote.config.system_enabled = false;
    remote.config.direct_remote_target = Some("buildbox".into());
    open_panel(&mut remote);
    let text = frame_rows(&remote.compose(160, 40).unwrap()).join("\n");
    assert!(text.contains("showing buildbox"), "{text}");
    assert!(
        remote.hits.settings_choices.is_empty(),
        "rows are not clickable"
    );
    remote.handle_input_bytes(b"\r");
    let unchanged = std::fs::read_to_string(&remote_path).unwrap();
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&remote_path);
    assert_eq!(unchanged, original);
}
