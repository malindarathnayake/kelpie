//! Opt-in real CLI qualification. Requires an isolated KELPIE_SOCKET_PATH and
//! the selected CLI's installed native Kelpie integration and authentication.
use super::*;

struct ProcessCleanup(Vec<(u32, u64)>);
impl Drop for ProcessCleanup {
    fn drop(&mut self) {
        for (root, token) in &self.0 {
            if crate::platform::process_start_token(*root) != Some(*token) {
                continue;
            }
            if let Some(tree) = crate::platform::owned_process_tree(*root) {
                let ids: Vec<_> = tree.iter().map(|p| (p.pid, p.start_token)).collect();
                super::super::agent_sleep_helpers::finish_owned_cleanup(&ids, &[]);
            }
        }
    }
}

async fn pump(app: &mut App) {
    app.drain_all_internal_events();
    while let Ok(message) = app.api_rx.try_recv() {
        let native_report = if let crate::api::schema::Method::PaneReportAgentSession(params) =
            &message.request.method
        {
            eprintln!(
                "Native session report: agent={}, reason={:?}, seq={:?}, id={:?}",
                params.agent, params.session_start_source, params.seq, params.agent_session_id
            );
            true
        } else {
            false
        };
        let reply = app.handle_api_request(message.request);
        if native_report {
            eprintln!("Native report response: {reply}");
            for terminal in app.state.terminals.values() {
                eprintln!("Resume phase after report: {:?}", terminal.sleep_phase);
            }
        }
        let _ = message.respond_to.send(reply);
    }
    app.finish_agent_wakes();
    tokio::time::sleep(Duration::from_millis(50)).await;
}

fn visible_text(app: &App, id: &TerminalId) -> String {
    app.terminal_runtimes
        .get(id)
        .and_then(|r| r.screen_text_snapshot())
        .map(|(_, snapshot)| {
            crate::terminal::snapshot_text(&snapshot.rows, usize::MAX, false, false).text
        })
        .unwrap_or_default()
}

#[tokio::test]
#[ignore = "manual native Codex resume/status probe; requires a retired disposable conversation"]
async fn codex_resume_native_status_probe() {
    let socket = crate::api::socket_path();
    assert!(socket
        .to_string_lossy()
        .contains("kelpie-sleep-smoke-probe-"));
    assert!(!socket.exists());
    let saved_id =
        std::env::var("KELPIE_SLEEP_SMOKE_EXISTING_ID").expect("disposable native conversation id");
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let hub = crate::api::EventHub::default();
    let _server = crate::api::start_server_with_stop_control(
        tx,
        hub.clone(),
        crate::server::shutdown::ServerStop::default(),
    )
    .unwrap();
    let mut app = App::new(
        &crate::config::Config::default(),
        crate::app::AppPolicy::TEST,
        None,
        rx,
        hub,
    );
    let ws = crate::workspace::Workspace::test_new("native-resume-probe");
    let pane = ws.tabs[0].root_pane;
    let id = ws.terminal_id(pane).unwrap().clone();
    app.state.workspaces = vec![ws];
    app.state.ensure_test_terminals();
    let cwd = std::env::current_dir().unwrap();
    app.state.terminals.get_mut(&id).unwrap().cwd = cwd.clone();
    let env = app.pane_launch_env(0, pane, Vec::new()).unwrap();
    let argv = vec!["codex".into(), "resume".into(), saved_id.clone()];
    let runtime = crate::terminal::TerminalRuntime::spawn_argv_command(
        pane,
        40,
        140,
        cwd,
        &argv,
        &env,
        crate::pane::AgentDetection::Enabled,
        app.state.pane_scrollback_limit_bytes,
        app.state.host_terminal_theme,
        app.pane_host_terminal_appearance(),
        app.event_tx.clone(),
        app.render_notify.clone(),
        app.render_dirty.clone(),
    )
    .unwrap();
    let root = runtime.child_pid().unwrap();
    let cleanup = ProcessCleanup(vec![(
        root,
        crate::platform::process_start_token(root).unwrap(),
    )]);
    app.terminal_runtimes.insert(id.clone(), runtime);
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        pump(&mut app).await;
        let screen = visible_text(&app, &id);
        if screen.contains("Update available") && screen.contains("esc skip") {
            app.terminal_runtimes
                .get(&id)
                .unwrap()
                .try_send_bytes(bytes::Bytes::from_static(b"\x1b"))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if app.state.terminals[&id].state == AgentState::Idle
            && screen.contains("KELPIE_SLEEP_READY")
        {
            break;
        }
        assert!(Instant::now() < deadline, "resume did not reach idle");
    }
    eprintln!(
        "Native report before prompt: {}",
        app.state.terminals[&id].persisted_agent_session.is_some()
    );
    app.terminal_runtimes
        .get(&id)
        .unwrap()
        .try_send_bytes(bytes::Bytes::from_static(b"/status"))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    app.terminal_runtimes
        .get(&id)
        .unwrap()
        .try_send_bytes(bytes::Bytes::from_static(b"\r"))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pump(&mut app).await;
        let screen = visible_text(&app, &id);
        if let Some(row) = screen.lines().find(|line| line.contains(&saved_id)) {
            eprintln!("Fresh native status identity row: {}", row.trim());
            let recent = app
                .terminal_runtimes
                .get(&id)
                .unwrap()
                .recent_unwrapped_text_snapshot(120)
                .text;
            for (kind, text) in [("visible", screen.as_str()), ("recent", recent.as_str())] {
                for (index, row) in text
                    .lines()
                    .enumerate()
                    .filter(|(_, row)| row.contains("/status") || row.contains(&saved_id))
                {
                    eprintln!("Status shape {kind} row{index}: {row:?}");
                }
            }
            break;
        }
        assert!(
            Instant::now() < deadline,
            "native /status did not expose the saved conversation id"
        );
    }
    app.terminal_runtimes
        .get(&id)
        .unwrap()
        .try_send_bytes(bytes::Bytes::from_static(b"\x1b"))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(cleanup);
    app.terminal_runtimes
        .remove(&id)
        .unwrap()
        .shutdown_for_agent_sleep();
}

#[tokio::test]
#[ignore = "launches an authenticated CLI; run alone with an isolated sleep-smoke socket"]
async fn agent_sleep_real_cli_retains_conversation_and_releases_processes() {
    native_sleep_cycle(false, None, 0, false).await;
}

#[tokio::test]
#[ignore = "launches through the user's interactive shell and agent.start; use an isolated sleep-smoke socket"]
async fn agent_sleep_shell_launch_retains_conversation_and_releases_processes() {
    native_sleep_cycle(true, None, 0, false).await;
}

#[tokio::test]
#[ignore = "qualifies repeated inline /status redraws using an explicitly supplied older Codex binary"]
async fn agent_sleep_legacy_repeated_status_cycle() {
    let executable =
        std::env::var("KELPIE_SLEEP_SMOKE_LEGACY_CODEX").expect("explicit legacy Codex executable");
    native_sleep_cycle(true, Some(std::path::Path::new(&executable)), 1, false).await;
}

#[tokio::test]
#[ignore = "accelerated Codex sleep with its real sibling updater; requires a fresh isolated CODEX_HOME"]
async fn agent_sleep_cold_codex_with_registered_updater() {
    let home = crate::integration::codex_dir().unwrap();
    assert!(home.to_string_lossy().contains("kelpie-sleep-smoke-"));
    assert!(super::super::agent_sleep_helpers::registered_codex_backend().is_none());
    assert!(super::super::agent_sleep_helpers::registered_codex_updater().is_none());
    native_sleep_cycle(false, None, 0, true).await;
}

struct LaunchDirectory(std::path::PathBuf);
impl Drop for LaunchDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn seed_inline_status_history(app: &mut App, id: &TerminalId, count: usize) {
    assert_eq!(
        count, 1,
        "one existing card reproduces full-screen replacement"
    );
    let runtime = app.terminal_runtimes.get(id).unwrap();
    assert!(!runtime.active_area_text().unwrap().contains("Session:"));
    runtime
        .try_send_bytes(bytes::Bytes::from_static(b"/status"))
        .unwrap();
    runtime.supervisor_activity().record_automatic_input();
    for _ in 0..8 {
        pump(app).await;
    }
    let runtime = app.terminal_runtimes.get(id).unwrap();
    assert!(runtime
        .active_area_text()
        .unwrap()
        .lines()
        .any(|line| line.trim() == "› /status"));
    let seq = runtime.content_seq();
    runtime
        .try_send_bytes(bytes::Bytes::from_static(b"\r"))
        .unwrap();
    runtime.supervisor_activity().record_automatic_input();
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        pump(app).await;
        let runtime = app.terminal_runtimes.get(id).unwrap();
        let screen = runtime.active_area_text().unwrap();
        let clean = crate::supervisor::draft::derive_draft(
            runtime.screen_bottom_styled_ansi(24).as_deref(),
            crate::supervisor::profile::profile_for(crate::detect::Agent::Codex),
            false,
            runtime.supervisor_activity().last_owner_input_ms(),
            runtime.supervisor_activity().last_output_ms(),
        ) == crate::api::schema::supervisor::DraftState::Clean;
        if runtime.content_seq() > seq
            && screen.contains("Session:")
            && screen
                .lines()
                .filter(|line| line.trim() == "/status")
                .count()
                == 1
            && clean
        {
            eprintln!("Seeded one existing inline status card before sleep");
            break;
        }
        assert!(
            Instant::now() < until,
            "inline native status did not finish: {screen}"
        );
    }
}

async fn native_sleep_cycle(
    shell_launch: bool,
    initial_executable: Option<&std::path::Path>,
    prior_status_cards: usize,
    cold_start_sleep_only: bool,
) {
    let socket = crate::api::socket_path();
    assert!(
        socket.to_string_lossy().contains("kelpie-sleep-smoke-"),
        "use an isolated smoke-test socket"
    );
    assert!(
        !socket.exists(),
        "test must never replace a running server socket"
    );
    let agent = std::env::var("KELPIE_SLEEP_SMOKE_AGENT").unwrap_or_else(|_| "codex".into());
    assert!(matches!(agent.as_str(), "codex" | "claude"));
    assert!(
        !crate::supervisor::enabled(),
        "qualify ordinary sessions with supervisor disabled"
    );
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let hub = crate::api::EventHub::default();
    let _server = crate::api::start_server_with_stop_control(
        tx,
        hub.clone(),
        crate::server::shutdown::ServerStop::default(),
    )
    .unwrap();
    let mut app = App::new(
        &crate::config::Config::default(),
        crate::app::AppPolicy::TEST,
        None,
        rx,
        hub,
    );
    // Sleep is opt-in; these live cycles need it on.
    app.agent_sleep_after_hours = 24;
    let cwd = std::env::current_dir().unwrap();
    let workspace = crate::workspace::Workspace::test_new("sleep-smoke");
    let pane = workspace.tabs[0].root_pane;
    let id = workspace.terminal_id(pane).unwrap().clone();
    app.state.workspaces = vec![workspace];
    app.state.ensure_test_terminals();
    app.state.terminals.get_mut(&id).unwrap().cwd = cwd.clone();
    app.state.active = Some(0);
    app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 120, 36);
    let mut extra_env = Vec::new();
    let launch_directory = initial_executable.map(|executable| {
        let directory = socket.with_extension("launch-bin");
        std::fs::create_dir(&directory).unwrap();
        std::os::unix::fs::symlink(executable, directory.join("codex")).unwrap();
        extra_env.push((
            "PATH".into(),
            format!("{}:{}", directory.display(), std::env::var("PATH").unwrap()),
        ));
        LaunchDirectory(directory)
    });
    let env = app.pane_launch_env(0, pane, extra_env).unwrap();
    let argv = vec![
        agent.clone(),
        "Reply with exactly KELPIE_SLEEP_READY. Do not use tools or edit files.".into(),
    ];
    let runtime = if shell_launch {
        crate::terminal::TerminalRuntime::spawn(
            pane,
            36,
            120,
            cwd.clone(),
            app.state.pane_scrollback_limit_bytes,
            app.state.host_terminal_theme,
            app.pane_host_terminal_appearance(),
            crate::pane::PaneShellConfig::new(&app.state.default_shell, app.state.shell_mode),
            &env,
            app.event_tx.clone(),
            app.render_notify.clone(),
            app.render_dirty.clone(),
        )
    } else {
        crate::terminal::TerminalRuntime::spawn_argv_command(
            pane,
            36,
            120,
            cwd,
            &argv,
            &env,
            crate::pane::AgentDetection::Enabled,
            app.state.pane_scrollback_limit_bytes,
            app.state.host_terminal_theme,
            app.pane_host_terminal_appearance(),
            app.event_tx.clone(),
            app.render_notify.clone(),
            app.render_dirty.clone(),
        )
    }
    .unwrap();
    let root = runtime.child_pid().unwrap();
    let mut cleanup = ProcessCleanup(vec![(
        root,
        crate::platform::process_start_token(root).unwrap(),
    )]);
    app.terminal_runtimes.insert(id.clone(), runtime);
    if let Some(directory) = &launch_directory {
        // macOS login-shell setup may reorder inherited PATH. Set the fixture
        // path after startup, before agent.start invokes the user's own function.
        // The production resume still uses the normal installed executable.
        for _ in 0..8 {
            pump(&mut app).await;
        }
        let path = directory.0.to_str().unwrap().replace('\'', "'\\''");
        let command = format!("export PATH='{path}':\"$PATH\"\r");
        let runtime = app.terminal_runtimes.get(&id).unwrap();
        runtime.try_send_bytes(bytes::Bytes::from(command)).unwrap();
        runtime.supervisor_activity().record_automatic_input();
        for _ in 0..8 {
            pump(&mut app).await;
        }
    }
    if shell_launch {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            pump(&mut app).await;
            let params = crate::api::schema::AgentStartParams {
                name: "native-shell-sleep".into(),
                kind: agent.clone(),
                pane_id: app.public_pane_id(0, pane).unwrap(),
                args: argv[1..].to_vec(),
                timeout_ms: Some(30_000),
            };
            if app.start_agent(params).is_ok() {
                break;
            }
            assert!(
                Instant::now() < until,
                "interactive shell did not accept agent.start"
            );
        }
    }
    let checkpoint_dir = socket.with_extension("state");
    std::fs::create_dir(&checkpoint_dir).unwrap();
    let checkpoint = checkpoint_dir.join("session.json");
    app.session_writer = std::sync::Arc::new(std::sync::Mutex::new(
        crate::persist::SessionWriter::at_path_for_test(checkpoint.clone()),
    ));
    app.policy.persist_session = true;
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut last_log = Instant::now();
    let mut backend = (agent == "codex")
        .then(super::super::agent_sleep_helpers::registered_codex_backend)
        .flatten();
    let mut aged = false;
    let mut existing_status_cards = None;
    let mut cold_updater = None;
    let saved_id = loop {
        pump(&mut app).await;
        app.check_agent_sleep(Instant::now(), &HashSet::new());
        let terminal = &app.state.terminals[&id];
        if terminal.sleep_phase == Some(SleepPhase::Asleep) {
            break terminal
                .sleeping_agent
                .as_ref()
                .unwrap()
                .session_ref
                .clone();
        }
        let text = app
            .terminal_runtimes
            .get(&id)
            .map(|r| r.recent_text_snapshot(24).text)
            .unwrap_or_default();
        if text.contains("Update available") && text.contains("esc skip") {
            let runtime = app.terminal_runtimes.get(&id).unwrap();
            runtime
                .try_send_bytes(bytes::Bytes::from_static(b"\x1b"))
                .unwrap();
            runtime.supervisor_activity().record_owner_input();
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }
        if last_log.elapsed() > Duration::from_secs(10) {
            eprintln!(
                "{agent} initial state {:?}, native id present={}, phase={:?}, probe={:?}, error={:?}, screen:\n{text}",
                terminal.state,
                terminal.persisted_agent_session.is_some(), terminal.sleep_phase, terminal.sleep_probe, terminal.restore_error
            );
            last_log = Instant::now();
        }
        assert!(
            Instant::now() < deadline,
            "CLI did not reach a saved idle conversation: {text}"
        );
        if terminal.state == AgentState::Idle
            && text.contains("KELPIE_SLEEP_READY")
            && terminal.sleep_phase.is_none()
            && !aged
        {
            // Let transient hook processes finish; retain every eligibility guard.
            tokio::time::sleep(Duration::from_secs(2)).await;
            pump(&mut app).await;
            if cold_start_sleep_only {
                assert_eq!(agent, "codex");
                let control = super::super::agent_sleep_helpers::registered_codex_backend()
                    .expect("fresh native daemon");
                let updater = super::super::agent_sleep_helpers::registered_codex_updater()
                    .expect("fresh native updater");
                let tree = crate::platform::owned_process_tree(root).unwrap();
                assert!(
                    tree.iter()
                        .any(|p| p.pid == updater.0 && p.parent_pid == root),
                    "reproduce the sibling updater under this frontend"
                );
                let ownership = super::super::agent_sleep_helpers::owned_idle_processes(
                    root,
                    crate::detect::Agent::Codex,
                    &app.state.terminals[&id].cwd,
                )
                .expect(
                    "the cold-start frontend must not be rejected because of its global updater",
                );
                assert!(ownership.protected.contains(&updater));
                assert!(ownership.protected.contains(&control.process));
                assert!(!ownership.exclusive.contains(&updater));
                cold_updater = Some(updater);
                backend = Some(control);
                eprintln!(
                    "Reproduced cold-start frontend {root} with registered sibling updater {}",
                    updater.0
                );
            }
            if prior_status_cards > 0 {
                let version = std::process::Command::new(initial_executable.unwrap())
                    .arg("--version")
                    .output()
                    .unwrap();
                let version = String::from_utf8(version.stdout).unwrap();
                let version = version.split_whitespace().last().unwrap();
                assert!(
                    visible_text(&app, &id).contains(&format!("v{version}")),
                    "the qualification must use the selected legacy CLI version"
                );
                seed_inline_status_history(&mut app, &id, prior_status_cards).await;
                let screen = app
                    .terminal_runtimes
                    .get(&id)
                    .unwrap()
                    .active_area_text()
                    .unwrap();
                let count = screen
                    .lines()
                    .filter(|line| line.trim() == "/status")
                    .count();
                assert_eq!(count, 1);
                existing_status_cards = Some(count);
            }
            if shell_launch && agent == "codex" {
                let ownership = super::super::agent_sleep_helpers::owned_idle_processes(
                    root,
                    crate::detect::Agent::Codex,
                    &app.state.terminals[&id].cwd,
                )
                .expect("the actual shell-launched private Codex tree must be eligible");
                assert!(
                    ownership.backend.is_none(),
                    "this qualification requires the user's existing private Codex shell wrapper"
                );
                let control = backend
                    .as_ref()
                    .expect("qualify coexistence with the unrelated shared daemon");
                assert!(ownership.protected.contains(&control.process));
                assert!(!ownership.exclusive.contains(&control.process));
                eprintln!("Shell-launched private Codex: {} owned processes, unrelated shared daemon {} protected", ownership.exclusive.len(), control.process.0);
            }
            // Advance only the idle clock; drive the real asynchronous eligibility path.
            let current_input = app
                .terminal_runtimes
                .get(&id)
                .and_then(|r| r.supervisor_activity().last_input_ms_for_sleep())
                .max(app.state.terminals[&id].last_state_change_ms);
            app.state
                .terminals
                .get_mut(&id)
                .unwrap()
                .idle_clock
                .observe(
                    true,
                    current_input,
                    crate::supervisor::now_ms().saturating_sub(24 * 3_600_000),
                );
            app.next_agent_sleep_check = Instant::now();
            aged = true;
        }
    };
    assert!(app.terminal_runtimes.get(&id).is_none());
    assert_eq!(
        app.state.terminals[&id].sleep_phase,
        Some(SleepPhase::Asleep)
    );
    let saved = app.state.terminals[&id].sleeping_agent.as_ref().unwrap();
    if let Some(before_count) = existing_status_cards {
        let after_count = saved
            .screen_text
            .lines()
            .filter(|line| line.trim() == "/status")
            .count();
        assert_eq!(
            after_count, before_count,
            "the native regression must exercise equal window counts"
        );
        eprintln!("Full-screen regression: status count remained {after_count}, but the fresh reply was accepted and the agent slept");
    }
    assert_eq!(saved.session_ref, saved_id);
    assert!(saved
        .cleanup_processes
        .iter()
        .all(|(pid, token)| !super::super::agent_sleep_helpers::identity_alive(*pid, *token)));
    assert!(std::fs::read_to_string(&checkpoint)
        .unwrap()
        .contains(&saved_id.value));
    eprintln!(
        "{agent}: sleeping record saved, {} owned processes stopped",
        saved.cleanup_processes.len()
    );
    if let Some(backend) = &backend {
        let deadline = Instant::now() + Duration::from_secs(100);
        loop {
            assert_eq!(
                crate::platform::process_start_token(backend.process.0),
                Some(backend.process.1),
                "shared daemon must survive"
            );
            let (loaded, status) =
                super::super::codex_sleep::observe_loaded_for_test(backend, &saved_id.value)
                    .unwrap();
            if !loaded.contains(&saved_id.value) && status == "notLoaded" {
                eprintln!("{agent}: native thread unloaded; durable conversation retained; shared daemon {} survived", backend.process.0);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "native thread stayed loaded after frontend stopped: {status}"
            );
            pump(&mut app).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    if cold_start_sleep_only {
        let updater = cold_updater.unwrap();
        assert_eq!(
            crate::platform::process_start_token(updater.0),
            Some(updater.1)
        );
        eprintln!("Codex sleep PASS: frontend stopped, thread unloaded, conversation saved; shared daemon and updater survived");
        if let Some(handle) = app.session_save_thread.take() {
            let _ = handle.join();
        }
        return;
    }
    assert!(app.wake_sleeping_agent(&id));
    let resumed_root = app.terminal_runtimes.get(&id).unwrap().child_pid().unwrap();
    cleanup.0.push((
        resumed_root,
        crate::platform::process_start_token(resumed_root).unwrap(),
    ));
    let deadline = Instant::now() + Duration::from_secs(150);
    while app.state.terminals[&id].sleep_phase.is_some() {
        let previous_probe = app.state.terminals[&id].sleep_probe;
        pump(&mut app).await;
        assert_ne!(
            app.state.terminals[&id].sleep_phase,
            Some(SleepPhase::Asleep),
            "Resume failed: {:?}; previous probe stage: {:?}",
            app.state.terminals[&id].restore_error,
            previous_probe
        );
        let screen = app
            .terminal_runtimes
            .get(&id)
            .and_then(|r| r.screen_text_snapshot())
            .map(|(_, snapshot)| {
                crate::terminal::snapshot_text(&snapshot.rows, usize::MAX, false, false).text
            })
            .unwrap_or_default();
        if screen.contains("Update available") && screen.contains("esc skip") {
            // Simulate the owner explicitly dismissing the visible startup notice;
            // production never selects or dismisses an updater automatically.
            assert!(app.dismiss_agent_sleep_startup(&id));
            eprintln!("{agent}: smoke owner pressed Escape to dismiss the update notice");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(
            Instant::now() < deadline,
            "resume did not confirm saved identity: {:?}",
            app.state.terminals[&id].restore_error
        );
    }
    let terminal = &app.state.terminals[&id];
    assert_eq!(
        terminal
            .hook_authority
            .as_ref()
            .and_then(|a| a.session_ref.as_ref())
            .or_else(|| terminal
                .persisted_agent_session
                .as_ref()
                .map(|s| &s.session_ref)),
        Some(&saved_id)
    );
    assert!(terminal.sleeping_agent.is_none());
    if let Some(backend) = &backend {
        let (loaded, status) =
            super::super::codex_sleep::observe_loaded_for_test(backend, &saved_id.value).unwrap();
        assert!(loaded.contains(&saved_id.value));
        assert_eq!(status, "idle");
        assert_eq!(
            crate::platform::process_start_token(backend.process.0),
            Some(backend.process.1)
        );
    }
    eprintln!("{agent}: native resume confirmed the same conversation and reached idle");
    drop(cleanup);
    if let Some(runtime) = app.terminal_runtimes.remove(&id) {
        runtime.shutdown_for_agent_sleep();
    }
    if let Some(handle) = app.session_save_thread.take() {
        let _ = handle.join();
    }
    let _ = std::fs::remove_dir_all(checkpoint_dir);
    drop(launch_directory);
}
