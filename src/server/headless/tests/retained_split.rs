use super::*;

fn add_terminal_observer(
    server: &mut HeadlessServer,
    client_id: u64,
    pane_id: crate::layout::PaneId,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    // Observers resolve the pane through the terminal registry, so move the
    // test runtime there; pane lookups still find it by terminal id.
    let terminal_id = server.app.state.workspaces[0]
        .terminal_id(pane_id)
        .expect("pane terminal id")
        .clone();
    server.app.state.ensure_test_terminals();
    if let Some(runtime) = server.app.state.workspaces[0]
        .test_runtimes
        .remove(&pane_id)
    {
        server
            .app
            .terminal_runtimes
            .insert(terminal_id.clone(), runtime);
    }
    let terminal_id = terminal_id.to_string();
    let (writer, _control_rx, render_rx) = test_client_writer();
    server.clients.insert(
        client_id,
        ClientConnection::new_with_mode(
            ClientConnectionMode::TerminalObserve { terminal_id },
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            client_id,
            RenderEncoding::TerminalAnsi,
            Some(writer),
        ),
    );
    render_rx
}

fn write_to_pane(server: &HeadlessServer, pane_id: crate::layout::PaneId, bytes: &[u8]) {
    server
        .app
        .state
        .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
        .expect("pane runtime")
        .test_process_pty_bytes(bytes);
}

#[tokio::test]
async fn shell_client_keeps_retained_patches_while_a_terminal_observer_is_attached() {
    let (mut server, shell_rx, pane_id) = retained_test_server(b"BASELINE");
    let observer_rx = add_terminal_observer(&mut server, 2, pane_id);
    server.render_and_stream();
    assert!(matches!(
        read_server_message(
            shell_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("initial shell surface")
        ),
        ServerMessage::PaneSurface(_)
    ));
    observer_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("initial observer frame");

    write_to_pane(&server, pane_id, b"\rPATCHED");
    assert!(
        server.render_retained_pane_surface_and_stream(&HashSet::from([pane_id])),
        "an observer must not force the shell client onto the full renderer"
    );
    match read_server_message(
        shell_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("shell patch"),
    ) {
        ServerMessage::PaneSurfacePatch(patch) => assert!(!patch.rows.is_empty()),
        other => panic!("expected a retained pane surface patch, got {other:?}"),
    }
    match read_server_message(
        observer_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("observer update"),
    ) {
        ServerMessage::Terminal(frame) => {
            // A diff against "BASELINE": the shared "A" is not re-sent.
            assert!(String::from_utf8_lossy(&frame.bytes).contains("TCHED"));
        }
        other => panic!("expected the observer's terminal frame, got {other:?}"),
    }
}

#[tokio::test]
async fn observer_alone_still_takes_the_full_renderer() {
    let (mut server, _shell_rx, pane_id) = retained_test_server(b"BASELINE");
    server.clients.remove(&1);
    let observer_rx = add_terminal_observer(&mut server, 2, pane_id);
    server.render_and_stream();
    observer_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("initial observer frame");

    write_to_pane(&server, pane_id, b"\rPATCHED");
    assert!(!server.render_retained_pane_surface_and_stream(&HashSet::from([pane_id])));
}

#[tokio::test]
async fn full_render_builds_session_metadata_once_for_all_shell_clients() {
    let (mut server, _shell_rx, _pane_id) = retained_test_server(b"BASELINE");
    let mut receivers = Vec::new();
    for client_id in 2..=4 {
        let (writer, control_rx, render_rx) = test_client_writer();
        server.clients.insert(
            client_id,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                client_id,
                RenderEncoding::SemanticFrame,
                Some(writer),
            ),
        );
        receivers.push((control_rx, render_rx));
    }
    let before = crate::app::App::test_metadata_snapshot_builds();
    server.render_and_stream();
    assert_eq!(
        crate::app::App::test_metadata_snapshot_builds() - before,
        1,
        "one metadata snapshot per render pass, not one per client"
    );
}
