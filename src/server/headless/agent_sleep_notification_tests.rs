use super::super::tests::{read_server_message, test_client_writer, test_headless_server};
use super::*;

struct Fixture {
    server: HeadlessServer,
    pane: crate::layout::PaneId,
    terminal: crate::terminal::TerminalId,
    foreground: std::sync::mpsc::Receiver<Vec<u8>>,
    background: std::sync::mpsc::Receiver<Vec<u8>>,
}

impl Fixture {
    fn new() -> Self {
        let mut server = test_headless_server();
        server.app.state.workspaces = ["resumed-agent", "visible-shell"]
            .map(crate::workspace::Workspace::test_new)
            .into();
        server.app.state.ensure_test_terminals();
        server.app.state.active = Some(1);
        server.app.state.toast_config.delay_seconds = 0;
        let pane = server.app.state.workspaces[0].tabs[0].root_pane;
        let terminal = server.app.state.workspaces[0]
            .terminal_id(pane)
            .unwrap()
            .clone();
        let (runtime, _input) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        server
            .app
            .terminal_runtimes
            .insert(terminal.clone(), runtime);
        server
            .app
            .state
            .terminals
            .get_mut(&terminal)
            .unwrap()
            .sleep_generation = 7;
        let (foreground_writer, foreground, _frames) = test_client_writer();
        let (background_writer, background, _background_frames) = test_client_writer();
        for (id, writer) in [(1, foreground_writer), (2, background_writer)] {
            server.clients.insert(
                id,
                ClientConnection::new(
                    (80, 24),
                    Default::default(),
                    id,
                    RenderEncoding::SemanticFrame,
                    Some(writer),
                ),
            );
        }
        server.foreground_client_id = Some(1);
        Self {
            server,
            pane,
            terminal,
            foreground,
            background,
        }
    }

    fn tagged(&self, generation: u64, event: AppEvent) -> AppEvent {
        AppEvent::AgentSleepRuntime {
            terminal_id: self.terminal.clone(),
            generation,
            event: Box::new(event),
        }
    }

    fn state(&self, state: crate::detect::AgentState) -> AppEvent {
        AppEvent::StateChanged {
            pane_id: self.pane,
            agent: Some(crate::detect::Agent::Codex),
            state,
            visible_blocker: false,
            visible_working: state == crate::detect::AgentState::Working,
            process_exited: false,
            observed_at: Instant::now(),
        }
    }

    fn control_messages(&mut self, client_id: u64) -> Vec<ServerMessage> {
        const BARRIER: &str = "test.agent-sleep-notification-barrier";
        assert!(self.server.send_to_client(
            client_id,
            ServerMessage::EndpointControl {
                kind: BARRIER.into(),
                data: String::new().into(),
            }
        ));
        let receiver = match client_id {
            1 => &self.foreground,
            2 => &self.background,
            _ => panic!("unknown fixture client"),
        };
        let mut messages = Vec::new();
        loop {
            let message = read_server_message(
                receiver
                    .recv_timeout(Duration::from_secs(1))
                    .expect("all earlier control messages must arrive before the barrier"),
            );
            if matches!(&message, ServerMessage::EndpointControl { kind, .. } if kind == BARRIER) {
                return messages;
            }
            messages.push(message);
        }
    }

    fn begin_work(&mut self) {
        let detected = self.tagged(
            7,
            AppEvent::AgentProcessDetected {
                pane_id: self.pane,
                agent: crate::detect::Agent::Codex,
                observed_at: Instant::now(),
            },
        );
        self.server.handle_internal_event_with_forwarding(detected);
        // Startup readiness completes acquisition; it is not a finished user turn.
        let initial_idle = self.tagged(7, self.state(crate::detect::AgentState::Idle));
        self.server
            .handle_internal_event_with_forwarding(initial_idle);
        for client in [1, 2] {
            assert!(
                !self.control_messages(client).iter().any(
                    |message| matches!(message, ServerMessage::SemanticNotification(notification)
                    if notification.kind == protocol::SemanticNotificationKind::Finished)
                ),
                "initial acquisition must not announce a completed turn"
            );
        }
        let working = self.tagged(7, self.state(crate::detect::AgentState::Working));
        self.server.handle_internal_event_with_forwarding(working);
        assert_eq!(
            self.server.app.state.terminals[&self.terminal].state,
            crate::detect::AgentState::Working
        );
        for client in [1, 2] {
            assert!(
                !self.control_messages(client).iter().any(
                    |message| matches!(message, ServerMessage::SemanticNotification(notification)
                    if notification.kind == protocol::SemanticNotificationKind::Finished)
                ),
                "starting work must not announce a completed turn"
            );
        }
    }
}

#[tokio::test]
async fn resumed_runtime_bell_and_clipboard_keep_foreground_only_routing() {
    let mut fixture = Fixture::new();
    let bell = fixture.tagged(
        7,
        AppEvent::TerminalBell {
            pane_id: fixture.pane,
            count: 2,
        },
    );
    assert!(!fixture.server.handle_internal_event_with_forwarding(bell));
    assert!(matches!(
        fixture.control_messages(1).as_slice(),
        [ServerMessage::TerminalBell { count: 2 }]
    ));
    assert!(fixture.control_messages(2).is_empty());

    let clipboard = fixture.tagged(
        7,
        AppEvent::ClipboardWrite {
            content: b"resumed clipboard".to_vec(),
        },
    );
    assert!(!fixture
        .server
        .handle_internal_event_with_forwarding(clipboard));
    let messages = fixture.control_messages(1);
    let [ServerMessage::Clipboard { data }] = messages.as_slice() else {
        panic!("foreground clipboard event");
    };
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap(),
        b"resumed clipboard"
    );
    assert!(fixture.control_messages(2).is_empty());
}

#[tokio::test]
async fn resumed_runtime_completion_is_forwarded_once_after_normal_state_acceptance() {
    let mut fixture = Fixture::new();
    fixture.begin_work();
    let idle = fixture.tagged(7, fixture.state(crate::detect::AgentState::Idle));
    assert!(fixture.server.handle_internal_event_with_forwarding(idle));
    assert_eq!(
        fixture.server.app.state.terminals[&fixture.terminal].state,
        crate::detect::AgentState::Idle
    );
    for client in [1, 2] {
        let notifications = fixture
            .control_messages(client)
            .into_iter()
            .filter_map(|message| {
                if let ServerMessage::SemanticNotification(notification) = message {
                    Some(notification)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            notifications.len(),
            1,
            "a completion must reach every shell exactly once"
        );
        assert_eq!(
            notifications[0].kind,
            protocol::SemanticNotificationKind::Finished
        );
        assert_eq!(notifications[0].agent.as_deref(), Some("codex"));
    }
    fixture.server.app.state.assert_invariants_for_test();
}

#[tokio::test]
async fn stale_runtime_generation_has_no_notification_or_exit_side_effects() {
    let mut fixture = Fixture::new();
    fixture.begin_work();
    for event in [
        AppEvent::TerminalBell {
            pane_id: fixture.pane,
            count: 3,
        },
        AppEvent::ClipboardWrite {
            content: b"stale clipboard".to_vec(),
        },
        fixture.state(crate::detect::AgentState::Idle),
        AppEvent::PaneDied {
            pane_id: fixture.pane,
            exit_reason: crate::platform::ChildExitReason::Exited,
        },
    ] {
        let stale = fixture.tagged(6, event);
        assert!(!fixture.server.handle_internal_event_with_forwarding(stale));
    }
    assert!(fixture.control_messages(1).is_empty());
    assert!(fixture.control_messages(2).is_empty());
    assert_eq!(
        fixture.server.app.state.terminals[&fixture.terminal].state,
        crate::detect::AgentState::Working
    );
    assert!(fixture.server.app.find_pane(fixture.pane).is_some());
    assert!(fixture
        .server
        .app
        .terminal_runtimes
        .get(&fixture.terminal)
        .is_some());
}

#[tokio::test]
async fn failed_wake_exit_is_intercepted_before_agent_exit_notifications() {
    let mut fixture = Fixture::new();
    fixture.begin_work();
    let terminal = fixture
        .server
        .app
        .state
        .terminals
        .get_mut(&fixture.terminal)
        .unwrap();
    terminal.sleep_phase = Some(crate::agent_sleep::SleepPhase::Waking {
        generation: 7,
        verified: false,
        ready: false,
        deadline: Instant::now() + Duration::from_secs(30),
        started_at_ms: crate::supervisor::now_ms(),
    });
    terminal.sleeping_agent = Some(crate::agent_sleep::SleepingAgent {
        source: "kelpie:codex".into(),
        agent: "codex".into(),
        session_ref: crate::agent_resume::AgentSessionRef::id("saved-notification-conversation")
            .unwrap(),
        resume_argv: vec![
            "codex".into(),
            "resume".into(),
            "saved-notification-conversation".into(),
        ],
        slept_at_ms: 1,
        terminal_title: None,
        cleanup_processes: Vec::new(),
        protected_processes: Vec::new(),
        cleanup_uncertain: false,
        next_cleanup_scan: None,
        screen_text: String::new(),
    });
    let died = fixture.tagged(
        7,
        AppEvent::PaneDied {
            pane_id: fixture.pane,
            exit_reason: crate::platform::ChildExitReason::Exited,
        },
    );
    fixture.server.handle_internal_event_with_forwarding(died);
    let terminal = &fixture.server.app.state.terminals[&fixture.terminal];
    assert_eq!(
        terminal.sleep_phase,
        Some(crate::agent_sleep::SleepPhase::Asleep)
    );
    assert_eq!(
        terminal.state,
        crate::detect::AgentState::Working,
        "ordinary pane-exit state publication must not run for a failed wake"
    );
    assert!(terminal.sleeping_agent.is_some());
    assert!(fixture.server.app.find_pane(fixture.pane).is_some());
    assert!(fixture.control_messages(1).is_empty());
    assert!(fixture.control_messages(2).is_empty());
}

#[tokio::test]
async fn app_render_impact_entry_filters_valid_runtime_events_exactly_once() {
    let mut fixture = Fixture::new();
    let detected = fixture.tagged(
        7,
        AppEvent::AgentProcessDetected {
            pane_id: fixture.pane,
            agent: crate::detect::Agent::Codex,
            observed_at: Instant::now(),
        },
    );
    assert!(fixture
        .server
        .app
        .handle_internal_event_with_render_impact(detected));
    let working = fixture.tagged(7, fixture.state(crate::detect::AgentState::Working));
    assert!(fixture
        .server
        .app
        .handle_internal_event_with_render_impact(working));
    assert_eq!(
        fixture.server.app.state.terminals[&fixture.terminal].state,
        crate::detect::AgentState::Working
    );
    let stale = fixture.tagged(6, fixture.state(crate::detect::AgentState::Idle));
    assert!(!fixture
        .server
        .app
        .handle_internal_event_with_render_impact(stale));
    assert_eq!(
        fixture.server.app.state.terminals[&fixture.terminal].state,
        crate::detect::AgentState::Working
    );
}
