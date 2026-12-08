use super::super::tests::{
    frame_text, read_server_message, test_client_writer, test_headless_server,
};
use super::*;

fn sleeping_server() -> (HeadlessServer, crate::terminal::TerminalId) {
    let mut server = test_headless_server();
    let workspace = crate::workspace::Workspace::test_new("sleep-render");
    let pane = workspace.tabs[0].root_pane;
    let id = workspace.terminal_id(pane).unwrap().clone();
    server.app.state.workspaces = vec![workspace];
    server.app.state.ensure_test_terminals();
    let terminal = server.app.state.terminals.get_mut(&id).unwrap();
    terminal.sleep_phase = Some(crate::agent_sleep::SleepPhase::Asleep);
    terminal.sleeping_agent = Some(crate::agent_sleep::SleepingAgent {
        source: "kelpie:codex".into(),
        agent: "codex".into(),
        session_ref: crate::agent_resume::AgentSessionRef::id("saved-render-conversation").unwrap(),
        resume_argv: vec![
            "codex".into(),
            "resume".into(),
            "saved-render-conversation".into(),
        ],
        slept_at_ms: 1,
        terminal_title: Some("Saved task".into()),
        cleanup_processes: Vec::new(),
        protected_processes: Vec::new(),
        cleanup_uncertain: false,
        next_cleanup_scan: None,
        screen_text: "Last saved text".into(),
    });
    (server, id)
}

#[tokio::test]
async fn direct_sleeping_and_failed_resume_frames_keep_attach_and_observe_clients_connected() {
    for observe in [false, true] {
        for error in [None, Some("The saved directory is unavailable.")] {
            let (mut server, id) = sleeping_server();
            server
                .app
                .state
                .terminals
                .get_mut(&id)
                .unwrap()
                .restore_error = error.map(str::to_owned);
            let mode = if observe {
                ClientConnectionMode::TerminalObserve {
                    terminal_id: id.to_string(),
                }
            } else {
                ClientConnectionMode::TerminalAttach {
                    terminal_id: id.to_string(),
                }
            };
            let (writer, control, render) = test_client_writer();
            server.clients.insert(
                7,
                ClientConnection::new_with_mode(
                    mode,
                    (100, 24),
                    crate::kitty_graphics::HostCellSize::default(),
                    7,
                    RenderEncoding::TerminalAnsi,
                    Some(writer),
                ),
            );

            server.render_and_stream();

            assert!(
                server.clients.contains_key(&7),
                "sleeping metadata still identifies a valid terminal"
            );
            assert!(
                server.app.terminal_runtimes.get(&id).is_none(),
                "rendering must not create a runtime"
            );
            let ServerMessage::Terminal(frame) =
                read_server_message(render.recv_timeout(Duration::from_secs(1)).unwrap())
            else {
                panic!("expected a sleeping terminal frame");
            };
            let text = String::from_utf8_lossy(&frame.bytes);
            assert!(text.contains("Last saved text"), "{text:?}");
            assert!(
                text.contains(error.unwrap_or("Sleeping to save computer resources")),
                "{text:?}"
            );
            while let Ok(message) = control.try_recv() {
                assert!(!matches!(
                    read_server_message(message),
                    ServerMessage::ServerShutdown { .. }
                ));
            }
        }
    }
}

#[tokio::test]
async fn direct_waking_frame_shows_startup_prompt_with_a_notice_and_hidden_cursor() {
    let (mut server, id) = sleeping_server();
    let terminal = server.app.state.terminals.get_mut(&id).unwrap();
    terminal.sleep_phase = Some(crate::agent_sleep::SleepPhase::Waking {
        generation: 1,
        verified: false,
        ready: false,
        deadline: Instant::now() + Duration::from_secs(30),
        started_at_ms: crate::supervisor::now_ms(),
    });
    let frame = sleeping_terminal_frame(terminal, Rect::new(0, 0, 100, 24)).unwrap();
    assert!(frame_text(&frame).contains("Resuming your saved conversation"));
    assert!(frame_text(&frame).contains("Last saved text"));
    assert!(frame.cursor.is_none());

    let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(
        100,
        24,
        b"\x1b[5;1HUpdate available. Press Esc to skip.",
    );
    server.app.terminal_runtimes.insert(id.clone(), runtime);
    let (writer, _control, render) = test_client_writer();
    server.clients.insert(
        7,
        ClientConnection::new_with_mode(
            ClientConnectionMode::TerminalAttach {
                terminal_id: id.to_string(),
            },
            (100, 24),
            crate::kitty_graphics::HostCellSize::default(),
            7,
            RenderEncoding::TerminalAnsi,
            Some(writer),
        ),
    );
    server.render_and_stream();
    let ServerMessage::Terminal(frame) =
        read_server_message(render.recv_timeout(Duration::from_secs(1)).unwrap())
    else {
        panic!("expected a waking terminal frame");
    };
    let text = String::from_utf8_lossy(&frame.bytes);
    assert!(text.contains("Resuming saved conversation"));
    assert!(text.contains("Esc can dismiss startup prompts. Other input is held."));
    assert!(text.contains("Update available. Press Esc to skip."));
    assert!(!text.contains("Last saved text"));
    assert!(
        text.contains("\x1b[?25l"),
        "the live startup cursor must remain hidden: {text:?}"
    );
    assert!(
        !text.contains("\x1b[?25h"),
        "startup must not show the cursor: {text:?}"
    );
    assert!(server.clients.contains_key(&7));
}

#[tokio::test]
async fn completed_wake_returns_to_the_ordinary_live_frame_path() {
    let (mut server, id) = sleeping_server();
    let terminal = server.app.state.terminals.get_mut(&id).unwrap();
    terminal.sleep_phase = None;
    terminal.sleeping_agent = None;
    assert!(sleeping_terminal_frame(terminal, Rect::new(0, 0, 80, 24)).is_none());
    let runtime =
        crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"Resumed live output");
    server.app.terminal_runtimes.insert(id.clone(), runtime);
    let (writer, _control, render) = test_client_writer();
    server.clients.insert(
        7,
        ClientConnection::new_with_mode(
            ClientConnectionMode::TerminalObserve {
                terminal_id: id.to_string(),
            },
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            7,
            RenderEncoding::TerminalAnsi,
            Some(writer),
        ),
    );
    server.render_and_stream();
    let ServerMessage::Terminal(frame) =
        read_server_message(render.recv_timeout(Duration::from_secs(1)).unwrap())
    else {
        panic!("expected the live terminal frame");
    };
    assert!(String::from_utf8_lossy(&frame.bytes).contains("Resumed live output"));
    assert!(server.clients.contains_key(&7));
}
