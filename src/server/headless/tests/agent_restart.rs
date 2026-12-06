//! Fork: "restart agents" control lane (0.3.5 spec 04, test plan 1).

use super::*;
use crate::protocol::agent_restart::{PlanDocument, PlanRequest, RunRequest, PLAN_KIND};

fn restart_documents(receiver: &std::sync::mpsc::Receiver<Vec<u8>>) -> Vec<PlanDocument> {
    let mut documents = Vec::new();
    while let Ok(bytes) = receiver.recv_timeout(Duration::from_millis(300)) {
        if let ServerMessage::EndpointControl { kind, data } = read_server_message(bytes) {
            if kind == PLAN_KIND {
                documents.push(serde_json::from_str(&data).expect("valid plan document"));
            }
        }
    }
    documents
}

/// One idle Claude pane with a clean prompt and a reported session, supervisor mode off,
/// and an attached shell client 91.
fn restart_server() -> (
    HeadlessServer,
    String,
    tokio::sync::mpsc::Receiver<Bytes>,
    std::sync::mpsc::Receiver<Vec<u8>>,
) {
    crate::supervisor::set_enabled_for_test(Some(false));
    let mut server = test_headless_server();
    let mut workspace = crate::workspace::Workspace::test_new("restart");
    let pane = workspace.tabs[0].root_pane;
    let rule = "─".repeat(40);
    let screen = format!("Done.\r\n\r\n{rule}\r\n❯ \r\n{rule}\r\n  ? for shortcuts");
    let (runtime, input) = crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
        80,
        24,
        0,
        screen.as_bytes(),
        8,
    );
    runtime.supervisor_activity().set_stamps_for_test(100, 0);
    workspace.insert_test_runtime(pane, runtime);
    server.app.state.workspaces = vec![workspace];
    server.app.state.ensure_test_terminals();
    server.app.state.active = Some(0);
    server.app.state.selected = 0;
    server.app.state.mode = crate::app::Mode::Terminal;
    let terminal_id = server.app.state.workspaces[0].tabs[0].panes[&pane]
        .attached_terminal_id
        .clone();
    let terminal = server.app.state.terminals.get_mut(&terminal_id).unwrap();
    terminal.set_detected_state(
        Some(crate::detect::Agent::Claude),
        crate::detect::AgentState::Idle,
    );
    terminal.persisted_agent_session = Some(crate::agent_resume::PersistedAgentSession {
        source: "kelpie:claude".into(),
        agent: "claude".into(),
        session_ref: crate::agent_resume::AgentSessionRef::id("sess-1").unwrap(),
    });
    let pane_id = server.app.public_pane_id(0, pane).unwrap();
    let (control, _render) = connect_test_shell(&mut server, 91, 100, 30);
    // Drop the connect-time frames.
    while control.recv_timeout(Duration::from_millis(100)).is_ok() {}
    (server, pane_id, input, control)
}

#[tokio::test]
async fn agent_restart_runs_only_from_an_attached_shell() {
    let _reset = SupervisorOverrideReset;
    let (mut server, pane_id, mut input, control) = restart_server();
    let run = RunRequest {
        agents: vec!["claude".into()],
        pane_ids: vec![pane_id.clone()],
    };

    // Not an attached shell client: no plan, no run, nothing written.
    server.handle_server_event(ServerEvent::ClientShellAgentRestartPlan {
        client_id: 4242,
        request: PlanRequest::default(),
    });
    assert!(
        !server.handle_server_event(ServerEvent::ClientShellAgentRestart {
            client_id: 4242,
            request: run.clone(),
        })
    );
    assert!(server.app.agent_restart_report().is_none());
    assert!(restart_documents(&control).is_empty());
    assert!(input.try_recv().is_err());

    // The attached shell gets the plan.
    server.handle_server_event(ServerEvent::ClientShellAgentRestartPlan {
        client_id: 91,
        request: PlanRequest::default(),
    });
    let documents = restart_documents(&control);
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0].plan.panes.len(), 1);
    assert_eq!(documents[0].plan.panes[0].pane_id, pane_id);
    assert!(documents[0].notice.is_none());

    // A live handoff refuses a run.
    server.handoff_in_progress = true;
    assert!(
        !server.handle_server_event(ServerEvent::ClientShellAgentRestart {
            client_id: 91,
            request: run.clone(),
        })
    );
    assert!(server.app.agent_restart_report().is_none());
    server.handoff_in_progress = false;

    // The owner's confirm starts the run and sends the exit at once.
    server.handle_server_event(ServerEvent::ClientShellAgentRestart {
        client_id: 91,
        request: run.clone(),
    });
    assert!(server.app.agent_restart_active());
    let documents = restart_documents(&control);
    assert_eq!(documents.last().unwrap().notice.as_deref(), Some("started"));
    let written = tokio::time::timeout(Duration::from_secs(2), input.recv())
        .await
        .expect("exit written")
        .expect("pane channel open");
    assert!(written.windows(5).any(|w| w == b"/exit"), "{written:?}");

    // A second confirm while running is refused and says so.
    server.handle_server_event(ServerEvent::ClientShellAgentRestart {
        client_id: 91,
        request: run,
    });
    let documents = restart_documents(&control);
    assert_eq!(
        documents.last().unwrap().notice.as_deref(),
        Some("restart_running")
    );
    shutdown_test_runtimes(&mut server);
}
