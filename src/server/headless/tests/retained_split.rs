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
async fn observer_render_between_retained_passes_keeps_rows_for_the_shell_client() {
    let (mut server, shell_rx, pane_id) = retained_test_server(b"BASELINE");
    let observer_rx = add_terminal_observer(&mut server, 2, pane_id);
    server.render_and_stream();
    shell_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("initial shell surface");
    observer_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("initial observer frame");
    let sources = HashSet::from([pane_id]);

    // The shell client's retained pass collects (and clears) the first write.
    write_to_pane(&server, pane_id, b"\rFIRST");
    assert!(server.render_retained_shell_surfaces(&sources));
    shell_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("first shell patch");

    // A PTY write lands after that collect and before the observer's render.
    write_to_pane(&server, pane_id, b"\r\nSECOND");
    server.render_and_stream_clients(&HashSet::from([2]));
    observer_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("observer frame");

    // The observer render must not consume the row the shell client still needs.
    assert!(server.render_retained_pane_surface_and_stream(&sources));
    match read_server_message(
        shell_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second shell patch"),
    ) {
        ServerMessage::PaneSurfacePatch(patch) => assert!(
            patch
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .any(|cell| cell.symbol == "S"),
            "the row written before the observer render reaches the shell client"
        ),
        other => panic!("expected a retained pane surface patch, got {other:?}"),
    }
}

#[tokio::test]
async fn observer_draw_in_a_generic_full_render_keeps_rows_for_the_shell_client() {
    let (mut server, shell_rx, pane_id) = retained_test_server(b"BASELINE");
    let observer_rx = add_terminal_observer(&mut server, 2, pane_id);
    server.render_and_stream();
    shell_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("initial shell surface");
    observer_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("initial observer frame");
    let sources = HashSet::from([pane_id]);

    // The shell client has drawn; a PTY write then lands before the observer's
    // draw in an unfiltered full render. Model that by running the generic
    // full render while only the observer is a render target.
    write_to_pane(&server, pane_id, b"\r\nSECOND");
    let shell = server.clients.remove(&1).expect("shell client");
    server.render_and_stream();
    observer_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("observer frame");
    server.clients.insert(1, shell);

    assert!(server.render_retained_pane_surface_and_stream(&sources));
    match read_server_message(
        shell_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("shell patch"),
    ) {
        ServerMessage::PaneSurfacePatch(patch) => assert!(
            patch
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .any(|cell| cell.symbol == "S"),
            "the row written before the observer draw reaches the shell client"
        ),
        other => panic!("expected a retained pane surface patch, got {other:?}"),
    }
}

fn add_shell_client(
    server: &mut HeadlessServer,
    client_id: u64,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (writer, _control_rx, render_rx) = test_client_writer();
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
    render_rx
}

fn patch_has_symbol(message: Vec<u8>, symbol: &str) -> bool {
    match read_server_message(message) {
        ServerMessage::PaneSurfacePatch(patch) => patch
            .rows
            .iter()
            .flat_map(|row| &row.cells)
            .any(|cell| cell.symbol == symbol),
        other => panic!("expected a retained pane surface patch, got {other:?}"),
    }
}

#[tokio::test]
async fn second_tui_draw_does_not_take_rows_the_first_tui_still_needs() {
    let (mut server, first_rx, pane_id) = retained_test_server(b"BASELINE");
    let second_rx = add_shell_client(&mut server, 2);
    server.render_and_stream();
    for rx in [&first_rx, &second_rx] {
        rx.recv_timeout(Duration::from_secs(2))
            .expect("initial shell surface");
    }

    // The first TUI has drawn; a PTY write lands before the second TUI draws.
    write_to_pane(&server, pane_id, b"\r\nSECOND");
    server.render_and_stream_clients(&HashSet::from([2]));
    second_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("second shell surface");

    // The second TUI's draw must leave the row for the first TUI's patch.
    assert!(server.render_retained_pane_surface_and_stream(&HashSet::from([pane_id])));
    assert!(patch_has_symbol(
        first_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first shell patch"),
        "S"
    ));
}

#[tokio::test]
async fn rows_the_retained_path_refused_do_not_stay_dirty_after_a_full_render() {
    let (mut server, shell_rx, pane_id) = retained_test_server(b"BASELINE");
    server.render_and_stream();
    shell_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("initial shell surface");
    let sources = HashSet::from([pane_id]);

    // A hyperlink row sends the retained path to the full renderer.
    write_to_pane(
        &server,
        pane_id,
        b"\r\n\x1b]8;;https://example.com\x1b\\LINK\x1b]8;;\x1b\\\r\n",
    );
    assert!(!server.render_retained_pane_surface_and_stream(&sources));
    server.render_and_stream();
    shell_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("full surface");

    // The full render cleared that row, so a later plain write is patched.
    write_to_pane(&server, pane_id, b"PLAIN");
    assert!(server.render_retained_pane_surface_and_stream(&sources));
    assert!(patch_has_symbol(
        shell_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("plain patch"),
        "P"
    ));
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
