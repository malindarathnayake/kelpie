use super::*;
use crate::agent_sleep::SleepPhase;

#[tokio::test]
async fn agent_sleep_tab_navigation_attempts_resume_before_idle_poll_is_due() {
    for route in ["client", "public", "deferred"] {
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("sleep-navigation");
        let second_tab = workspace.test_add_tab(Some("sleeping"));
        let pane = workspace.tabs[second_tab].root_pane;
        let id = workspace.terminal_id(pane).unwrap().clone();
        server.app.state.workspaces = vec![workspace];
        server.app.state.ensure_test_terminals();
        server.app.state.active = Some(0);
        server.app.state.mode = crate::app::Mode::Terminal;
        let tab_id = server.app.public_tab_id(0, second_tab).unwrap();
        let (control, _) = connect_matching_test_shell(&mut server, 61);
        let _ = control.recv().unwrap();
        let terminal = server.app.state.terminals.get_mut(&id).unwrap();
        terminal.sleep_phase = Some(SleepPhase::Asleep);
        terminal.sleeping_agent = Some(crate::agent_sleep::SleepingAgent {
            source: "kelpie:codex".into(),
            agent: "codex".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("saved-navigation-conversation")
                .unwrap(),
            resume_argv: vec![
                "codex".into(),
                "resume".into(),
                "saved-navigation-conversation".into(),
            ],
            slept_at_ms: 1,
            terminal_title: None,
            cleanup_processes: Vec::new(),
            protected_processes: Vec::new(),
            cleanup_uncertain: true,
            next_cleanup_scan: None,
            screen_text: "saved conversation".into(),
        });
        // A cleanup guard provides observable wake-attempt evidence without
        // launching a native CLI or relying on the scheduler's minute timer.
        server.app.next_agent_sleep_check = Instant::now() + Duration::from_secs(60);
        server.app.has_agent_wakes = false;
        if route == "deferred" {
            let client = server.clients.get_mut(&61).unwrap();
            client.shell_endpoint_command_in_flight = true;
            client.shell_endpoint_command_surface_revision = Some(client.shell_projection_revision);
            client.shell_deferred_navigation_response = Some(Vec::new());
            let data = serde_json::to_vec(&serde_json::json!({
                "id": "open-sleeping-tab", "result": {
                    "type": "worktree_opened", "tab": { "tab_id": tab_id }
                }
            }))
            .unwrap();
            server.handle_server_event(ServerEvent::ClientShellEndpointResponseChunkReady {
                client_id: 61,
                boot_id: server.client_shell_boot_id.clone(),
                request_id: "open-sleeping-tab".into(),
                final_chunk: true,
                data,
            });
        } else {
            let (respond_to, response) = std::sync::mpsc::channel();
            let request = api::ApiRequestMessage {
                request: api::schema::Request {
                    id: "select-sleeper".into(),
                    method: api::schema::Method::TabFocus(api::schema::TabTarget { tab_id }),
                },
                respond_to,
                response_write_complete: None,
            };
            if route == "public" {
                server.handle_api_request_with_shutdown_check(request);
            } else {
                server.handle_client_shell_api_request(61, request);
            }
            assert!(!response.recv().unwrap().contains("\"error\""));
        }
        assert!(
            server.app.state.terminals[&id].restore_error.is_some(),
            "selecting the sleeping tab must attempt resume before any scheduler poll"
        );
        assert!(server.app.next_agent_sleep_check > Instant::now());
        assert!(server.app.terminal_runtimes.get(&id).is_none());
        shutdown_test_runtimes(&mut server);
    }
}

fn sleeping_input_server() -> (
    HeadlessServer,
    crate::terminal::TerminalId,
    tokio::sync::mpsc::Receiver<Bytes>,
) {
    let mut server = test_headless_server();
    let workspace = crate::workspace::Workspace::test_new("sleep-input");
    let pane = workspace.tabs[0].root_pane;
    let id = workspace.terminal_id(pane).unwrap().clone();
    server.app.state.workspaces = vec![workspace];
    server.app.state.ensure_test_terminals();
    let (runtime, input) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
    server.app.terminal_runtimes.insert(id.clone(), runtime);
    server.app.state.terminals.get_mut(&id).unwrap().sleep_phase = Some(SleepPhase::Waking {
        generation: 1,
        verified: false,
        ready: false,
        deadline: Instant::now() + Duration::from_secs(30),
        started_at_ms: crate::supervisor::now_ms(),
    });
    server.app.has_agent_wakes = true;
    server.clients.insert(
        7,
        ClientConnection::new_with_mode(
            ClientConnectionMode::TerminalAttach {
                terminal_id: id.to_string(),
            },
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            7,
            RenderEncoding::TerminalAnsi,
            None,
        ),
    );
    (server, id, input)
}

#[tokio::test]
async fn sleep_check_input_cancels_even_on_overflow_and_never_reaches_replacement_shell() {
    for oversized in [false, true] {
        let (mut server, id, mut input) = sleeping_input_server();
        server.app.state.terminals.get_mut(&id).unwrap().sleep_phase = Some(SleepPhase::Checking {
            generation: 0,
            root: (u32::MAX, 1),
            frontend: (u32::MAX, 2),
            input_at_start: None,
            started_at_ms: crate::supervisor::now_ms(),
            deadline: Instant::now() + Duration::from_secs(30),
            session: None,
            cancelled: false,
            next_check_at: Instant::now(),
        });
        server.handle_server_event(ServerEvent::ClientInput {
            client_id: 7,
            data: if oversized {
                vec![b'x'; 1_048_577]
            } else {
                b"held agent task".to_vec()
            },
        });
        assert!(matches!(
            server.app.state.terminals[&id].sleep_phase,
            Some(SleepPhase::Checking {
                cancelled: true,
                ..
            })
        ));
        assert!(input.try_recv().is_err());
        // A normal shell respawn clears the phase but retains the terminal ID.
        server.app.state.terminals.get_mut(&id).unwrap().sleep_phase = None;
        server.poll_agent_sleep(Instant::now());
        assert!(
            input.try_recv().is_err(),
            "agent task must never be shell input"
        );
        assert!(server.sleep_input_queue.is_empty());
    }
}

#[tokio::test]
async fn agent_sleep_holds_first_input_until_both_identity_and_readiness_are_confirmed() {
    let (mut server, id, mut input) = sleeping_input_server();
    server.handle_server_event(ServerEvent::ClientInput {
        client_id: 7,
        data: b"first prompt".to_vec(),
    });
    assert!(input.try_recv().is_err());
    server.poll_agent_sleep(Instant::now());
    assert!(input.try_recv().is_err());
    let terminal = server.app.state.terminals.get_mut(&id).unwrap();
    if let Some(SleepPhase::Waking {
        generation,
        deadline,
        started_at_ms,
        ..
    }) = terminal.sleep_phase
    {
        terminal.sleep_phase = Some(SleepPhase::Waking {
            generation,
            verified: true,
            ready: false,
            deadline,
            started_at_ms,
        });
    }
    terminal.state = crate::detect::AgentState::Idle;
    server.poll_agent_sleep(Instant::now());
    assert!(input.try_recv().is_err());
    let terminal = server.app.state.terminals.get_mut(&id).unwrap();
    if let Some(SleepPhase::Waking {
        generation,
        deadline,
        started_at_ms,
        ..
    }) = terminal.sleep_phase
    {
        terminal.sleep_phase = Some(SleepPhase::Waking {
            generation,
            verified: true,
            ready: true,
            deadline,
            started_at_ms,
        });
    }
    server.poll_agent_sleep(Instant::now());
    assert_eq!(input.try_recv().unwrap().as_ref(), b"first prompt");
    assert!(input.try_recv().is_err());
    assert!(server.sleep_input_queue.is_empty());
}

#[tokio::test]
async fn agent_sleep_holds_clipboard_paths_and_drops_disconnected_client_input() {
    let (mut server, id, mut input) = sleeping_input_server();
    assert_eq!(
        server.paste_client_clipboard_image_path(
            7,
            protocol::ClientClipboardImageTarget::DirectTerminal,
            "/tmp/image.png".into()
        ),
        (true, true)
    );
    assert!(input.try_recv().is_err());
    assert_eq!(server.sleep_input_queue[&id].len(), 1);
    server.remove_client_and_resize_if_needed(7);
    assert!(server.sleep_input_queue.is_empty());
    assert!(input.try_recv().is_err());
}

#[tokio::test]
async fn agent_sleep_rejects_oversized_paste_without_growing_the_input_queue() {
    let (mut server, id, mut input) = sleeping_input_server();
    server.handle_server_event(ServerEvent::ClientInput {
        client_id: 7,
        data: vec![b'x'; 1_048_577],
    });
    assert!(server.sleep_input_queue[&id].is_empty());
    assert!(input.try_recv().is_err());
}

#[tokio::test]
async fn agent_sleep_drops_pointer_input_until_the_conversation_is_ready() {
    let (mut server, _, mut input) = sleeping_input_server();
    assert!(!server.handle_terminal_attach_scroll(
        7,
        AttachScrollSource::Wheel,
        AttachScrollDirection::Down,
        3,
        Some(1),
        Some(1),
        0
    ));
    assert!(!server.handle_terminal_attach_mouse(
        7,
        protocol::ClientMouseKind::Down(protocol::ClientMouseButton::Left),
        protocol::ClientMousePosition::Cell { column: 1, row: 1 },
        None,
        0,
        1
    ));
    assert!(input.try_recv().is_err());
}

#[tokio::test]
async fn agent_sleep_visibility_includes_every_attached_client_and_excludes_metadata_clients() {
    let (mut server, id, _) = sleeping_input_server();
    assert!(server.visible_agent_terminals().contains(&id));
    server.clients.get_mut(&7).unwrap().mode = ClientConnectionMode::TerminalObserve {
        terminal_id: id.to_string(),
    };
    assert!(server.visible_agent_terminals().contains(&id));
    server.clients.get_mut(&7).unwrap().mode = ClientConnectionMode::ClientShell;
    server.clients.get_mut(&7).unwrap().shell_surface_active = false;
    assert!(!server.visible_agent_terminals().contains(&id));
}

#[tokio::test]
async fn agent_sleep_allows_only_explicit_escape_past_the_unverified_input_queue() {
    let (mut server, id, mut input) = sleeping_input_server();
    server.handle_server_event(ServerEvent::ClientInput {
        client_id: 7,
        data: b"held task".to_vec(),
    });
    server.handle_server_event(ServerEvent::ClientInput {
        client_id: 7,
        data: b"\x1b".to_vec(),
    });
    assert_eq!(input.try_recv().unwrap().as_ref(), b"\x1b");
    server.handle_server_event(ServerEvent::ClientInput {
        client_id: 7,
        data: b"\r".to_vec(),
    });
    server.handle_server_event(ServerEvent::ClientInput {
        client_id: 7,
        data: b"\x1b[A".to_vec(),
    });
    assert!(input.try_recv().is_err());
    assert_eq!(server.sleep_input_queue[&id].len(), 3);
    assert!(matches!(
        server.app.state.terminals[&id].sleep_phase,
        Some(SleepPhase::Waking {
            verified: false,
            ..
        })
    ));
}

fn finish_verified_wake(server: &mut HeadlessServer, id: &crate::terminal::TerminalId) {
    let terminal = server.app.state.terminals.get_mut(id).unwrap();
    if let Some(SleepPhase::Waking {
        generation,
        deadline,
        started_at_ms,
        ..
    }) = terminal.sleep_phase
    {
        terminal.sleep_phase = Some(SleepPhase::Waking {
            generation,
            deadline,
            started_at_ms,
            verified: true,
            ready: true,
        });
    } else {
        panic!("expected a waking terminal");
    }
    terminal.state = crate::detect::AgentState::Idle;
    server.poll_agent_sleep(Instant::now());
}

#[tokio::test]
async fn agent_sleep_delivers_held_task_in_order_to_original_terminal_after_navigation() {
    let (mut server, original, mut original_input) = sleeping_input_server();
    let original_pane = server.app.state.workspaces[0].tabs[0].root_pane;
    let pane_id = server.app.public_pane_id(0, original_pane).unwrap();
    let other = crate::workspace::Workspace::test_new("navigated-away");
    let other_id = other.terminal_id(other.tabs[0].root_pane).unwrap().clone();
    server.app.state.workspaces.push(other);
    server.app.state.ensure_test_terminals();
    let (other_runtime, mut other_input) =
        crate::terminal::TerminalRuntime::test_with_channel(80, 24);
    server.app.terminal_runtimes.insert(other_id, other_runtime);
    server.app.state.active = Some(0);
    let client = server.clients.get_mut(&7).unwrap();
    client.mode = ClientConnectionMode::ClientShell;
    client.shell_surface_active = true;
    client.shell_location = None;

    assert!(
        server.handle_server_event(ServerEvent::ClientShellPaneInput {
            client_id: 7,
            pane_id: pane_id.clone(),
            events: vec![protocol::ClientPaneInputEvent::TextCommit("review ".into())],
        })
    );
    assert_eq!(
        server.paste_client_clipboard_image_path(
            7,
            protocol::ClientClipboardImageTarget::Pane(pane_id.clone()),
            "/tmp/held-image.png".into()
        ),
        (true, true)
    );
    assert!(
        server.handle_server_event(ServerEvent::ClientShellPaneInput {
            client_id: 7,
            pane_id,
            events: vec![
                protocol::ClientPaneInputEvent::TextCommit(" please".into()),
                supervisor_key(
                    protocol::ClientKeyCode::Enter,
                    protocol::ClientKeyKind::Press
                )
            ],
        })
    );
    assert!(original_input.try_recv().is_err());
    assert!(other_input.try_recv().is_err());
    server.app.state.active = Some(1);
    assert!(!server.shell_client_views_pane(7, 0, original_pane));

    finish_verified_wake(&mut server, &original);

    let mut delivered = Vec::new();
    while let Ok(bytes) = original_input.try_recv() {
        delivered.extend_from_slice(&bytes);
    }
    assert_eq!(delivered, b"review /tmp/held-image.png please\r");
    assert!(
        other_input.try_recv().is_err(),
        "navigation must never retarget held input"
    );
    assert_eq!(
        server.app.state.active,
        Some(1),
        "delivery must not steal focus"
    );
    assert!(server.sleep_input_queue.is_empty());
    assert!(server
        .app
        .terminal_runtimes
        .get(&original)
        .unwrap()
        .supervisor_activity()
        .last_owner_input_ms()
        .is_some());
}

#[tokio::test]
async fn agent_sleep_discards_shell_pointer_events_before_queueing_and_keeps_text() {
    let (mut server, id, mut input) = sleeping_input_server();
    let mouse = protocol::ClientPaneInputEvent::Mouse {
        kind: protocol::ClientMouseKind::Down(protocol::ClientMouseButton::Left),
        position: protocol::ClientMousePosition::Cell { column: 12, row: 9 },
        geometry: None,
        modifiers: 0,
        lines: 1,
    };
    assert!(!server.queue_agent_sleep_input(
        id.clone(),
        super::super::agent_sleep::SleepingInput::Event(ServerEvent::ClientShellPaneInput {
            client_id: 7,
            pane_id: "original-before-move".into(),
            events: vec![mouse.clone()]
        }),
        7
    ));
    assert!(server.sleep_input_queue.is_empty());
    assert!(server.queue_agent_sleep_input(
        id.clone(),
        super::super::agent_sleep::SleepingInput::Event(ServerEvent::ClientShellPaneInput {
            client_id: 7,
            pane_id: "original-before-move".into(),
            events: vec![
                mouse,
                protocol::ClientPaneInputEvent::TextCommit("kept text".into())
            ]
        }),
        7
    ));
    let [super::super::agent_sleep::SleepingInput::Event(ServerEvent::ClientShellPaneInput {
        events,
        ..
    })] = server.sleep_input_queue[&id].as_slice()
    else {
        panic!("one held shell event");
    };
    assert_eq!(
        events,
        &[protocol::ClientPaneInputEvent::TextCommit(
            "kept text".into()
        )]
    );

    finish_verified_wake(&mut server, &id);

    assert_eq!(input.try_recv().unwrap().as_ref(), b"kept text");
    assert!(
        input.try_recv().is_err(),
        "stale mouse coordinates must never be delivered"
    );
}

#[tokio::test]
async fn agent_sleep_delivery_discards_disconnected_client_even_without_prior_queue_purge() {
    let (mut server, id, mut input) = sleeping_input_server();
    server.handle_server_event(ServerEvent::ClientInput {
        client_id: 7,
        data: b"abandoned task".to_vec(),
    });
    server.clients.remove(&7);
    finish_verified_wake(&mut server, &id);
    assert!(input.try_recv().is_err());
    assert!(server.sleep_input_queue.is_empty());
}
