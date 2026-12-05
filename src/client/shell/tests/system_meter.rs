//! Fork: the system meter in the tab bar (spec 0.3.5 §5, unit S7).

use super::*;
use crate::protocol::system_stats::{
    SystemIpDocument, SystemStatsInterest, SystemStatsSubscribe, SystemStatsUpdate,
};
use crate::system_stats::model::{HostStats, HostStatsReport};
use crossterm::event::MouseEvent;

const IP: &str = "203.0.113.7";

pub(super) fn update(revision: u64, cpu: f32) -> SystemStatsUpdate {
    SystemStatsUpdate {
        revision,
        server_now_ms: None,
        report: HostStatsReport {
            enabled: true,
            host: Some(HostStats {
                cpu_percent: Some(cpu),
                ram_used_bytes: Some(41),
                ram_total_bytes: Some(100),
                gpus: Vec::new(),
                sampled_at_ms: crate::supervisor::now_ms(),
                interval_ms: 3_000,
            }),
            ..HostStatsReport::default()
        },
    }
}

pub(super) fn ip(generation: u64, address: Option<&str>) -> SystemIpDocument {
    SystemIpDocument {
        generation,
        ip: address.map(|address| address.parse().unwrap()),
        checked_at_ms: None,
    }
}

pub(super) fn system_state(tabs: usize) -> ClientShellState {
    let mut snapshot = snapshot();
    snapshot
        .tabs
        .extend((2..=tabs).map(|number| ClientShellTab {
            tab_id: format!("tab_{number}"),
            workspace_id: "ws_1".into(),
            number,
            label: number.to_string(),
            custom_label: false,
            zoomed: false,
            focused: false,
            agent_status: AgentStatus::Idle,
        }));
    let mut config = ClientShellConfig::from_config(&Config::default());
    config.hide_tab_bar_when_single_tab = true;
    config.mobile_width_threshold = 0;
    // Tests may themselves run inside a Kelpie pane.
    config.nested_in_pane = false;
    let mut state = ClientShellState::new(config);
    state.set_snapshot(Box::new(snapshot));
    state.set_pane_surface(surface());
    state.set_endpoint_system_supported(&ClientEndpointId::Local, true, true);
    state
}

fn tab_bar_text(state: &mut ClientShellState, cols: u16) -> String {
    frame_rows(&state.compose(cols, 30).unwrap()).join("\n")
}

pub(super) fn click(state: &mut ClientShellState, rect: Rect) {
    state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x,
        row: rect.y,
        modifiers: KeyModifiers::empty(),
    })]);
}

#[test]
fn system_meter_renders_forces_the_tab_bar_and_opens_settings() {
    let mut state = system_state(1);
    let surface_before = state.surface_size(160, 30);
    assert!(!tab_bar_text(&mut state, 160).contains("cpu"));

    assert!(state.receive_system_stats(&ClientEndpointId::Local, update(1, 23.4)));
    assert!(state.receive_system_ip(&ClientEndpointId::Local, ip(1, Some(IP))));
    assert_ne!(
        state.surface_size(160, 30),
        surface_before,
        "the bar is forced"
    );
    let text = tab_bar_text(&mut state, 160);
    assert!(text.contains(&format!("cpu 23%  ram 41%  {IP}")), "{text}");
    let meter = state.hits.system_meter;
    assert_eq!(meter.width, 29);

    click(&mut state, meter);
    // The system action opens settings › system.
    match &state.overlay {
        Some(ClientShellOverlay::Settings(settings)) => {
            assert_eq!(settings.section, ClientSettingsSection::System)
        }
        _ => panic!("settings expected"),
    }

    // 64 columns: hidden, no hit target.
    let mut narrow = system_state(1);
    narrow.receive_system_stats(&ClientEndpointId::Local, update(1, 23.4));
    let text = tab_bar_text(&mut narrow, 64);
    assert!(!text.contains("c23") && !text.contains("cpu"), "{text}");
    assert!(narrow.hits.system_meter.is_empty());
}

#[test]
fn system_meter_yields_the_shared_budget_to_usage() {
    let usage = super::usage::live_document();
    let mut both = system_state(1);
    both.set_endpoint_account_usage_supported(&ClientEndpointId::Local, true);
    both.receive_account_usage(&ClientEndpointId::Local, usage.clone());
    both.receive_system_stats(&ClientEndpointId::Local, update(1, 23.4));
    both.receive_system_ip(&ClientEndpointId::Local, ip(1, Some(IP)));
    let mut usage_only = system_state(1);
    usage_only.set_endpoint_account_usage_supported(&ClientEndpointId::Local, true);
    usage_only.receive_account_usage(&ClientEndpointId::Local, usage);

    let mut seen = Vec::new();
    let mut last_width = 0;
    for cols in 60..=220 {
        both.compose(cols, 30).unwrap();
        usage_only.compose(cols, 30).unwrap();
        // The usage meter is placed exactly as if the system meter were absent.
        assert_eq!(both.hits.usage_meter, usage_only.hits.usage_meter, "{cols}");
        let system = both.hits.system_meter;
        if !system.is_empty() {
            let usage = both.hits.usage_meter;
            assert!(usage.is_empty() || system.right() < usage.x, "{cols}");
            assert!(
                both.hits
                    .tabs
                    .iter()
                    .all(|(tab, _)| tab.right() <= system.x),
                "{cols}"
            );
        }
        assert!(
            system.width >= last_width,
            "tiers only widen with the terminal"
        );
        last_width = system.width;
        if seen.last() != Some(&system.width) {
            seen.push(system.width);
        }
    }
    // Hidden, short, long, long with IP.
    assert_eq!(seen, [0, 7, 16, 29], "{seen:?}");
}

#[test]
fn same_width_figures_never_move_the_tabs() {
    let mut state = system_state(20);
    state.receive_system_stats(&ClientEndpointId::Local, update(1, 23.0));
    state.compose(100, 30).unwrap();
    assert!(!state.hits.system_meter.is_empty());
    state.tab_scroll = 2;

    assert!(state.receive_system_stats(&ClientEndpointId::Local, update(2, 24.0)));
    state.compose(100, 30).unwrap();
    assert_eq!(state.tab_scroll, 2, "same width: no reveal");

    // One more digit changes the reserved width: the focused tab is revealed.
    assert!(state.receive_system_stats(&ClientEndpointId::Local, update(3, 100.0)));
    state.compose(100, 30).unwrap();
    assert_eq!(state.tab_scroll, 0);
}

#[test]
fn only_visible_changes_ask_for_a_repaint() {
    let mut state = system_state(1);
    let local = ClientEndpointId::Local;
    let start = std::time::Instant::now();
    let start_ms = 1_000_000;
    let at = |state: &mut ClientShellState, offset_ms: u64| {
        state.sidebar_test_clock = Some((
            start + std::time::Duration::from_millis(offset_ms),
            start_ms + offset_ms,
        ));
    };
    let sample = |revision: u64, cpu: f32, sampled_at_ms: u64| {
        let mut update = update(revision, cpu);
        update.report.host.as_mut().unwrap().sampled_at_ms = sampled_at_ms;
        update
    };
    at(&mut state, 0);
    assert!(state.receive_system_stats(&local, sample(1, 23.4, start_ms)));
    // Same rounded figures, newer sample: nothing to repaint.
    assert!(!state.receive_system_stats(&local, sample(2, 22.6, start_ms)));
    // An older revision is dropped.
    assert!(!state.receive_system_stats(&local, sample(1, 80.0, start_ms)));
    assert!(state.receive_system_stats(&local, sample(3, 80.0, start_ms)));

    // Before the deadline (three 3 s intervals) a tick changes nothing.
    at(&mut state, 8_999);
    assert!(!state.tick_system_meter(start + std::time::Duration::from_millis(8_999)));
    // Crossing it dims the figures: exactly one repaint, then quiet.
    at(&mut state, 9_000);
    assert!(state.tick_system_meter(start + std::time::Duration::from_millis(9_000)));
    let dimmed = state.system.meter().unwrap().tiers[0].spans[1].1;
    assert!(dimmed.add_modifier.contains(Modifier::DIM));
    for offset in [9_001, 20_000, 60_000] {
        at(&mut state, offset);
        assert!(!state.tick_system_meter(start + std::time::Duration::from_millis(offset)));
    }
    // A fresh sample of the same figures undims it.
    assert!(state.receive_system_stats(&local, sample(4, 80.0, start_ms + 60_000)));

    // Twenty idle composes and ticks with nothing new: no meter change.
    let meter = state.system.meter().cloned();
    for _ in 0..20 {
        state.compose(160, 30).unwrap();
        assert!(!state.tick_system_meter(start + std::time::Duration::from_millis(60_000)));
    }
    assert_eq!(state.system.meter().cloned(), meter);
}

#[test]
fn ip_generations_opt_out_and_unsupported_endpoints() {
    let mut state = system_state(1);
    let local = ClientEndpointId::Local;
    state.receive_system_stats(&local, update(1, 10.0));
    assert!(state.receive_system_ip(&local, ip(5, Some(IP))));
    assert!(tab_bar_text(&mut state, 200).contains(IP));
    // Debug output never shows the address.
    assert!(!format!("{:?}", state.system).contains(IP));
    // A late document from before the opt-out is dropped.
    assert!(!state.receive_system_ip(&local, ip(4, Some("198.51.100.1"))));
    // Opt-out: a newer cleared document removes the address.
    assert!(state.receive_system_ip(&local, ip(6, None)));
    assert!(!tab_bar_text(&mut state, 200).contains(IP));
    assert!(!state.receive_system_ip(&local, ip(5, Some(IP))));

    // A reconnect starts over: a restarted server's generations are taken.
    state.set_endpoint_system_supported(&local, true, true);
    assert!(state.system.report(&local).is_none());
    state.receive_system_stats(&local, update(1, 10.0));
    assert!(state.receive_system_ip(&local, ip(1, Some(IP))));

    // Another endpoint's address is never kept.
    let remote = ClientEndpointId::Ssh(crate::client::endpoint::ProfileId::generate());
    state.set_endpoint_system_supported(&remote, true, true);
    assert!(!state.receive_system_ip(&remote, ip(1, Some("198.51.100.2"))));

    // A server without the capabilities is never shown or asked.
    let mut old = system_state(1);
    old.set_endpoint_system_supported(&local, false, false);
    assert!(!old.receive_system_stats(&local, update(1, 10.0)));
    assert!(!old.receive_system_ip(&local, ip(1, Some(IP))));
    assert!(!tab_bar_text(&mut old, 200).contains("cpu"));
    assert!(old.system_subscription_changes().is_empty());
}

pub(super) fn interest(
    messages: &[(ClientEndpointId, ClientMessage)],
) -> Option<SystemStatsInterest> {
    messages.iter().find_map(|(_, message)| match message {
        ClientMessage::EndpointControl { kind, data }
            if kind == crate::protocol::endpoint::SYSTEM_STATS_SUBSCRIBE_KIND =>
        {
            SystemStatsSubscribe::parse(data).map(|subscribe| subscribe.interest)
        }
        _ => None,
    })
}

fn ip_subscription(messages: &[(ClientEndpointId, ClientMessage)]) -> Option<bool> {
    messages.iter().find_map(|(_, message)| match message {
        ClientMessage::EndpointControl { kind, data }
            if kind == crate::protocol::endpoint::SYSTEM_IP_SUBSCRIBE_KIND =>
        {
            crate::protocol::system_stats::SystemIpSubscribe::parse(data)
                .map(|subscribe| subscribe.subscribed)
        }
        _ => None,
    })
}

#[test]
fn subscriptions_and_reload_follow_the_tab_bar_setting() {
    let mut state = system_state(1);
    let local = ClientEndpointId::Local;
    let on = state.system_subscription_changes();
    assert_eq!(interest(&on), Some(SystemStatsInterest::Summary));
    assert_eq!(ip_subscription(&on), Some(true));
    assert!(state.system_subscription_changes().is_empty(), "sent once");

    state.receive_system_stats(&local, update(1, 10.0));
    state.receive_system_ip(&local, ip(1, Some(IP)));
    let mut config = Config::default();
    config.system.tab_bar = false;
    // A rejected [system] section keeps the last good value.
    state
        .config
        .apply_live_config(&config, &[], &["system".to_string()]);
    assert!(state.system_subscription_changes().is_empty());
    state.config.apply_live_config(&config, &[], &[]);
    let off = state.system_subscription_changes();
    assert_eq!(interest(&off), Some(SystemStatsInterest::Off));
    assert_eq!(
        ip_subscription(&off),
        Some(false),
        "the IP feed is withdrawn"
    );
    let text = tab_bar_text(&mut state, 200);
    assert!(!text.contains("cpu") && !text.contains(IP));
    assert!(state.hits.system_meter.is_empty());
    assert!(!format!("{:?}", state.system).contains("ips: 1"));
    assert!(
        !state.receive_system_ip(&local, ip(2, Some(IP))),
        "hidden: not kept"
    );

    // Reload applied twice (key, then the server's notice): sent once.
    config.system.tab_bar = true;
    state.config.apply_live_config(&config, &[], &[]);
    state.config.apply_live_config(&config, &[], &[]);
    let back = state.system_subscription_changes();
    assert_eq!(interest(&back), Some(SystemStatsInterest::Summary));
    assert_eq!(ip_subscription(&back), Some(true));
    assert!(state.system_subscription_changes().is_empty());

    // A reconnect asks again.
    state.set_endpoint_system_supported(&local, true, true);
    assert_eq!(
        interest(&state.system_subscription_changes()),
        Some(SystemStatsInterest::Summary)
    );
}

#[test]
fn a_window_inside_a_kelpie_pane_never_asks_for_the_ip() {
    let mut state = system_state(1);
    state.config.nested_in_pane = true;
    let messages = state.system_subscription_changes();
    assert_eq!(interest(&messages), Some(SystemStatsInterest::Summary));
    assert!(!messages.iter().any(|(_, message)| matches!(
        message,
        ClientMessage::EndpointControl { kind, .. }
            if kind == crate::protocol::endpoint::SYSTEM_IP_SUBSCRIBE_KIND
    )));
}
