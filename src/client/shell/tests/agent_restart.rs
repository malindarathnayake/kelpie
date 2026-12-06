//! Fork: "restart agents" review dialog (0.3.5 spec 04, D4).

use super::*;
use crate::api::schema::restart::{
    AgentRestartAction, AgentRestartOutcome, AgentRestartPlan, AgentRestartPlanPane,
    AgentRestartReason, AgentRestartRunPane, AgentRestartRunReport,
};
use crate::protocol::agent_restart::{PlanDocument, PlanRequest, RunRequest};

fn pane(id: &str, agent: &str, reason: Option<AgentRestartReason>) -> AgentRestartPlanPane {
    AgentRestartPlanPane {
        pane_id: id.into(),
        workspace_id: "ws_1".into(),
        workspace_label: "api".into(),
        agent: agent.into(),
        action: if reason.is_none() {
            AgentRestartAction::Restart
        } else {
            AgentRestartAction::Skip
        },
        reason,
        delegated: false,
    }
}

fn plan_document() -> PlanDocument {
    PlanDocument {
        plan: AgentRestartPlan {
            pane_cap: 32,
            panes: vec![
                pane("w1:p1", "claude", None),
                pane("w1:p2", "codex", None),
                pane("w1:p3", "claude", Some(AgentRestartReason::Working)),
                pane("w1:p4", "agy", Some(AgentRestartReason::AgentUnverified)),
            ],
            run: None,
        },
        notice: None,
    }
}

fn controls(outcome: &ClientShellInput, kind: &str) -> Vec<String> {
    outcome
        .requests
        .iter()
        .filter_map(|request| match request {
            ClientMessage::EndpointControl { kind: sent, data } if sent == kind => {
                Some(data.to_string())
            }
            _ => None,
        })
        .collect()
}

fn open_dialog() -> (ClientShellState, ClientShellInput) {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    let mut outcome = ClientShellInput::default();
    state.record_binding(
        crate::input::KeybindMatch::Action(crate::input::KeybindAction::RestartAgents),
        &mut outcome,
    );
    (state, outcome)
}

#[test]
fn dialog_asks_for_the_plan_and_sends_only_ticked_restartable_panes() {
    let (mut state, opened) = open_dialog();
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::AgentRestart(_))
    ));
    let requests = controls(&opened, crate::protocol::agent_restart::PLAN_REQUEST_KIND);
    assert_eq!(requests.len(), 1);
    let request = PlanRequest::parse(&requests[0]).expect("plan request");
    assert_eq!(request.agents, vec!["claude", "codex", "agy"]);
    assert!(opened.actions.is_empty(), "no API method is used");

    // Enter while the plan is loading sends nothing.
    let early = state.handle_input_bytes(b"\r");
    assert!(controls(&early, crate::protocol::agent_restart::RUN_KIND).is_empty());

    assert!(state.receive_agent_restart(&ClientEndpointId::Local, plan_document()));
    let frame = state.compose(106, 30).expect("dialog");
    let text = frame
        .cells
        .chunks(frame.width as usize)
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Restart agents"), "{text}");
    assert!(text.contains("skip · busy"), "{text}");
    assert!(text.contains("skip · awaits live test"), "{text}");
    assert!(text.contains("1 of 2 restartable panes ticked"), "{text}");

    // Claude rows start ticked; codex does not. Ticking a skipped row does nothing.
    state.handle_input_bytes(b"jj ");
    let sent = state.handle_input_bytes(b"\r");
    let runs = controls(&sent, crate::protocol::agent_restart::RUN_KIND);
    assert_eq!(runs.len(), 1);
    let run = RunRequest::parse(&runs[0]).expect("run request");
    assert_eq!(run.pane_ids, vec!["w1:p1"]);
    assert!(sent.actions.is_empty());
}

#[test]
fn nothing_ticked_sends_nothing() {
    let (mut state, _) = open_dialog();
    state.receive_agent_restart(&ClientEndpointId::Local, plan_document());
    state.handle_input_bytes(b" ");
    let sent = state.handle_input_bytes(b"\r");
    assert!(controls(&sent, crate::protocol::agent_restart::RUN_KIND).is_empty());
    let Some(ClientShellOverlay::AgentRestart(dialog)) = state.overlay.as_ref() else {
        panic!("dialog stays open");
    };
    assert!(dialog.notice.as_deref().unwrap().contains("Nothing ticked"));
}

#[test]
fn finished_run_is_reported_once_after_the_dialog_closed() {
    let (mut state, _) = open_dialog();
    state.receive_agent_restart(&ClientEndpointId::Local, plan_document());
    state.handle_input_bytes(b"\x1b");
    assert!(state.overlay.is_none());
    let run = AgentRestartRunReport {
        active: false,
        started_at_ms: 5,
        finished_at_ms: Some(9),
        panes: vec![AgentRestartRunPane {
            pane_id: "w1:p1".into(),
            agent: "claude".into(),
            outcome: AgentRestartOutcome::Restarted,
            reason: Some(AgentRestartReason::Verified),
            error_code: None,
            resume_submit_id: Some("restart-1-0-resume".into()),
        }],
    };
    let document = PlanDocument {
        plan: AgentRestartPlan {
            pane_cap: 32,
            panes: Vec::new(),
            run: Some(run),
        },
        notice: None,
    };
    assert!(state.receive_agent_restart(&ClientEndpointId::Local, document.clone()));
    assert_eq!(
        state
            .copy_feedback
            .as_ref()
            .map(|feedback| feedback.message.as_str()),
        Some("restart agents: 1 restarted, 0 skipped, 0 failed")
    );
    assert!(!state.receive_agent_restart(&ClientEndpointId::Local, document));
}

#[test]
fn global_menu_opens_the_restart_dialog() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    let items = crate::client::shell::global_menu::global_menu_items(&snapshot());
    let index = items
        .iter()
        .position(|(label, _)| *label == "restart agents")
        .expect("menu item");
    let mut outcome = ClientShellInput::default();
    state.activate_global_menu_item(index, &mut outcome);
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::AgentRestart(_))
    ));
    assert_eq!(
        controls(&outcome, crate::protocol::agent_restart::PLAN_REQUEST_KIND).len(),
        1
    );
}
