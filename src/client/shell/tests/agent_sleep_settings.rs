use super::*;
use crate::api::schema::{Method, ResponseResult};
use crate::client::endpoint::{
    ClientEndpointId, ClientEndpointStatus, ProfileId, SavedSshEndpoint,
};
use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

fn state() -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    state
}

fn open(state: &mut ClientShellState) -> ClientShellInput {
    state.open_settings_overlay();
    let mut outcome = ClientShellInput::default();
    state.select_settings_section(ClientSettingsSection::Agents, &mut outcome);
    outcome
}

fn settings(state: &ClientShellState) -> &ClientSettingsOverlay {
    match state.overlay.as_ref() {
        Some(ClientShellOverlay::Settings(settings)) => settings,
        other => panic!("expected settings, got {other:?}"),
    }
}

fn request(outcome: &ClientShellInput) -> (ClientEndpointId, String, crate::api::schema::Request) {
    match outcome.actions.as_slice() {
        [ClientShellAction::Endpoint {
            endpoint_id,
            boot_id,
            request,
        }] => (
            endpoint_id.clone(),
            boot_id.clone(),
            request.as_ref().clone(),
        ),
        other => panic!("expected one endpoint action, got {other:?}"),
    }
}

fn acknowledge(state: &mut ClientShellState, outcome: &ClientShellInput, after_hours: u32) {
    let (_, boot_id, request) = request(outcome);
    state.handle_endpoint_result(
        &boot_id,
        &request.id,
        Ok(ResponseResult::AgentSleepSettings { after_hours }),
    );
}

fn loaded() -> ClientShellState {
    let mut state = state();
    let outcome = open(&mut state);
    acknowledge(&mut state, &outcome, 24);
    state
}

#[test]
#[ignore = "exports production-rendered settings frames for PR screenshots"]
fn export_agent_sleep_settings_frames() {
    let directory = std::path::PathBuf::from(
        std::env::var("KELPIE_SLEEP_SETTINGS_PREVIEW").expect("preview output directory"),
    );
    std::fs::create_dir_all(&directory).unwrap();
    let mut state = loaded();
    for (name, help) in [("settings", false), ("learn-more", true)] {
        if let Some(ClientShellOverlay::Settings(settings)) = state.overlay.as_mut() {
            settings.agent_sleep.help = help;
            if help {
                settings.selected = 0;
            }
        }
        let frame = state.compose(110, 35).expect("settings frame");
        std::fs::write(
            directory.join(format!("{name}.json")),
            serde_json::to_vec(&frame.frame).unwrap(),
        )
        .unwrap();
    }
}

fn text(state: &mut ClientShellState, width: u16, height: u16) -> String {
    frame_rows(&state.compose(width, height).expect("frame")).join("\n")
}

fn click(state: &mut ClientShellState, rect: Rect) -> ClientShellInput {
    state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + rect.width / 2,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    })])
}

#[test]
fn agent_sleep_settings_load_server_value_before_allowing_edits() {
    let mut state = state();
    let outcome = open(&mut state);
    let (endpoint, _, first) = request(&outcome);
    assert_eq!(endpoint, ClientEndpointId::Local);
    assert!(matches!(first.method, Method::SessionSleepSettingsGet(_)));
    assert!(settings(&state).agent_sleep.loading);
    assert_eq!(settings(&state).agent_sleep.hours, None);
    assert!(state.handle_input_bytes(b"\r").actions.is_empty());

    // Selecting this section again does not create competing GET requests.
    let mut again = ClientShellInput::default();
    state.select_settings_section(ClientSettingsSection::Agents, &mut again);
    assert!(again.actions.is_empty());
    acknowledge(&mut state, &outcome, 24);
    assert!(!settings(&state).agent_sleep.loading);
    assert_eq!(settings(&state).agent_sleep.hours, Some(24));
    assert!(text(&mut state, 100, 40).contains("Put agents to sleep after 24 hours of inactivity"));
}

#[test]
fn agent_sleep_settings_keyboard_waits_for_effective_server_acknowledgement() {
    let mut state = loaded();
    state.handle_input_bytes(b"j"); // 24 -> 48 hours
    let outcome = state.handle_input_bytes(b"\r");
    let (_, _, sent) = request(&outcome);
    assert!(
        matches!(sent.method, Method::SessionSleepSettingsSet(params) if params.after_hours == 48)
    );
    assert_eq!(settings(&state).agent_sleep.hours, Some(24));
    assert!(settings(&state).agent_sleep.loading);
    assert!(state.handle_input_bytes(b"\r").actions.is_empty());

    // The effective response is authoritative, even if it differs from the request.
    acknowledge(&mut state, &outcome, 12);
    assert_eq!(settings(&state).agent_sleep.hours, Some(12));
    assert_eq!(settings(&state).selected, 4);
    assert!(text(&mut state, 100, 40).contains("after 12 hours of inactivity"));
}

#[test]
fn agent_sleep_settings_mouse_can_choose_never_and_open_help_without_a_write() {
    let mut state = loaded();
    state.compose(100, 40).unwrap();
    let never = state
        .hits
        .settings_choices
        .iter()
        .find(|(_, index)| *index == 0)
        .unwrap()
        .0;
    let outcome = click(&mut state, never);
    let (_, _, sent) = request(&outcome);
    assert!(
        matches!(sent.method, Method::SessionSleepSettingsSet(params) if params.after_hours == 0)
    );
    assert_eq!(settings(&state).agent_sleep.hours, Some(24));
    acknowledge(&mut state, &outcome, 0);
    assert!(text(&mut state, 100, 40).contains("Agents will stay awake"));

    let help = state
        .hits
        .settings_choices
        .iter()
        .find(|(_, index)| *index == 8)
        .unwrap()
        .0;
    assert!(click(&mut state, help).actions.is_empty());
    assert!(settings(&state).agent_sleep.help);
    assert!(text(&mut state, 100, 40).contains("Browser page state"));
    assert!(state.handle_input_bytes(b"\x1b").actions.is_empty());
    assert!(!settings(&state).agent_sleep.help);
    assert_eq!(settings(&state).agent_sleep.hours, Some(0));
}

#[test]
fn agent_sleep_settings_failed_save_keeps_the_last_acknowledged_value() {
    let mut state = loaded();
    state.select_settings_choice(0);
    let outcome = state.handle_input_bytes(b"\r");
    let (_, boot_id, sent) = request(&outcome);
    state.handle_endpoint_result(
        &boot_id,
        &sent.id,
        Err(ClientShellEndpointError {
            code: Some("save_failed".into()),
            message: "Could not save the server setting".into(),
        }),
    );
    assert_eq!(settings(&state).agent_sleep.hours, Some(24));
    assert!(!settings(&state).agent_sleep.loading);
    assert_eq!(
        settings(&state).agent_sleep.error.as_deref(),
        Some("Could not save the server setting")
    );
}

#[test]
fn agent_sleep_settings_unsupported_server_does_not_apply_a_local_fallback() {
    let mut state = state();
    state.set_endpoint_methods(Some(vec!["ping".into()]));
    let outcome = open(&mut state);
    assert!(outcome.actions.is_empty());
    assert_eq!(settings(&state).agent_sleep.hours, None);
    assert!(!settings(&state).agent_sleep.loading);
    assert!(settings(&state).agent_sleep.error.is_some());
    assert!(state.handle_input_bytes(b"\r").actions.is_empty());
}

#[test]
fn agent_sleep_settings_late_reply_cannot_overwrite_reopened_settings() {
    let mut state = state();
    let old = open(&mut state);
    state.cancel_settings_overlay();
    let current = open(&mut state);
    acknowledge(&mut state, &old, 1);
    assert_eq!(settings(&state).agent_sleep.hours, None);
    assert!(settings(&state).agent_sleep.loading);
    acknowledge(&mut state, &current, 24);
    assert_eq!(settings(&state).agent_sleep.hours, Some(24));
}

#[test]
fn agent_sleep_settings_reply_does_not_move_selection_in_another_section() {
    let mut state = state();
    let outcome = open(&mut state);
    state.select_settings_section(
        ClientSettingsSection::Sound,
        &mut ClientShellInput::default(),
    );
    state.select_settings_choice(1);
    acknowledge(&mut state, &outcome, 24);
    assert_eq!(settings(&state).section, ClientSettingsSection::Sound);
    assert_eq!(settings(&state).selected, 1);
    assert_eq!(settings(&state).agent_sleep.hours, Some(24));
}

#[test]
fn agent_sleep_settings_targets_the_remote_server_and_never_writes_local_config() {
    let mut state = state();
    let profile = SavedSshEndpoint {
        id: ProfileId::parse("0123456789abcdef0123456789abcdef").unwrap(),
        label: "Remote build".into(),
        target: "dev@build.example".into(),
        session: "agents".into(),
        enabled: true,
    };
    let endpoint = ClientEndpointId::Ssh(profile.id.clone());
    state.set_endpoint_catalog(&[profile]);
    state.set_endpoint_status(&endpoint, ClientEndpointStatus::Online);
    let mut remote = snapshot();
    remote.boot_id = "remote-sleep-boot".into();
    state.set_endpoint_snapshot(&endpoint, Box::new(remote));
    assert!(state.activate_endpoint_projection(&endpoint));
    let local_path = std::env::temp_dir().join(format!(
        "kelpie-sleep-settings-{}-{}.toml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let original = "# local file remains unchanged\n[session]\nagent_sleep_after_hours = 3\n";
    std::fs::write(&local_path, original).unwrap();
    state.config.local_config_path = local_path.clone();

    let get = open(&mut state);
    assert_eq!(request(&get).0, endpoint);
    acknowledge(&mut state, &get, 48);
    state.select_settings_choice(5);
    let set = state.handle_input_bytes(b"\r");
    let (target, boot, sent) = request(&set);
    assert_eq!(target, endpoint);
    assert_eq!(boot, "remote-sleep-boot");
    let json = serde_json::to_value(sent).unwrap();
    assert_eq!(json["method"], "session.sleep_settings.set");
    assert_eq!(json["params"]["after_hours"], 24);
    acknowledge(&mut state, &set, 24);
    assert_eq!(std::fs::read_to_string(&local_path).unwrap(), original);
    let _ = std::fs::remove_file(local_path);
}

#[test]
fn agent_sleep_settings_small_panel_keeps_selected_choice_and_help_accessible() {
    let mut state = loaded();
    state.select_settings_choice(8);
    let rendered = text(&mut state, 48, 18);
    assert!(rendered.contains("Learn more..."), "{rendered}");
    let popup = state.hits.settings_popup;
    assert!(state
        .hits
        .settings_choices
        .iter()
        .all(|(rect, _)| rect.y < popup.bottom()));
    state.handle_input_bytes(b"\r");
    assert!(settings(&state).agent_sleep.help);
    let first = text(&mut state, 48, 18);
    for _ in 0..30 {
        state.handle_input_bytes(b"j");
    }
    let last = text(&mut state, 48, 18);
    assert_ne!(first, last);
    assert!(last.contains("awake"), "{last}");
    assert!(state
        .hits
        .settings_choices
        .iter()
        .all(|(rect, _)| rect.y < state.hits.settings_popup.bottom()));
    state.handle_input_bytes(b"\x1b");
    assert!(!settings(&state).agent_sleep.help);
    assert_eq!(settings(&state).agent_sleep.hours, Some(24));
}
