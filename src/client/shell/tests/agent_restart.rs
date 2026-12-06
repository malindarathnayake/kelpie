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
        plan_id: Some(41),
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
    assert_eq!(
        run.plan_id,
        Some(41),
        "the confirm names the plan it was shown"
    );
    assert!(sent.actions.is_empty());

    // The plan is used: a second confirm reloads it instead of sending a run.
    state.receive_agent_restart(
        &ClientEndpointId::Local,
        PlanDocument {
            plan: AgentRestartPlan {
                pane_cap: 32,
                panes: Vec::new(),
                run: None,
            },
            plan_id: None,
            notice: Some("plan_stale".into()),
        },
    );
    let again = state.handle_input_bytes(b"\r");
    assert!(controls(&again, crate::protocol::agent_restart::RUN_KIND).is_empty());
    assert_eq!(
        controls(&again, crate::protocol::agent_restart::PLAN_REQUEST_KIND).len(),
        1
    );
}

#[test]
fn a_window_too_short_to_list_the_rows_cannot_confirm() {
    // MEDIUM 2: in a 10-row terminal the header and controls take every row, so no pane
    // is shown; Enter must not confirm the preselected panes.
    let (mut state, _) = open_dialog();
    state.receive_agent_restart(&ClientEndpointId::Local, plan_document());
    state.compose(80, 10).expect("frame");
    assert!(state.hits.agent_restart_rows.is_empty(), "no row drawn");
    let sent = state.handle_input_bytes(b"\r");
    assert!(controls(&sent, crate::protocol::agent_restart::RUN_KIND).is_empty());
    assert!(dialog(&state)
        .notice
        .as_deref()
        .is_some_and(|notice| notice.contains("too small")));
    // Once the rows can be shown, the same plan is confirmed.
    state.compose(106, 30).expect("frame");
    let sent = state.handle_input_bytes(b"\r");
    assert_eq!(
        controls(&sent, crate::protocol::agent_restart::RUN_KIND).len(),
        1
    );
}

#[test]
fn a_refused_confirm_does_not_guess_the_reason() {
    // LOW 5: the server answers `nothing_to_restart` for any skip reason, such as a
    // session change on an idle pane, so the notice must not claim the panes are busy.
    let (mut state, _) = open_dialog();
    state.receive_agent_restart(&ClientEndpointId::Local, plan_document());
    state.receive_agent_restart(
        &ClientEndpointId::Local,
        PlanDocument {
            plan: AgentRestartPlan {
                pane_cap: 32,
                panes: Vec::new(),
                run: None,
            },
            plan_id: None,
            notice: Some("nothing_to_restart".into()),
        },
    );
    let notice = dialog(&state).notice.clone().unwrap_or_default();
    assert!(!notice.contains("idle"), "{notice}");
    assert!(notice.contains("press r"), "{notice}");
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
            exit_submit_id: Some("restart-1-0-exit".into()),
            resume_submit_id: Some("restart-1-0-resume".into()),
        }],
    };
    let document = PlanDocument {
        plan: AgentRestartPlan {
            pane_cap: 32,
            panes: Vec::new(),
            run: Some(run),
        },
        plan_id: None,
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

fn dialog(
    state: &ClientShellState,
) -> &crate::client::shell::agent_restart::ClientAgentRestartOverlay {
    let Some(ClientShellOverlay::AgentRestart(dialog)) = state.overlay.as_ref() else {
        panic!("restart dialog open");
    };
    dialog
}

#[test]
fn ticks_stop_at_the_pane_cap_and_unticked_rows_do_not_count() {
    // M6: the cap applies to the selection; preselection and ticking stop at it.
    let (mut state, _) = open_dialog();
    let mut panes: Vec<_> = (0..3)
        .map(|i| pane(&format!("w1:p{i}"), "codex", None))
        .collect();
    panes.extend((3..6).map(|i| pane(&format!("w1:p{i}"), "claude", None)));
    state.receive_agent_restart(
        &ClientEndpointId::Local,
        PlanDocument {
            plan: AgentRestartPlan {
                pane_cap: 2,
                panes,
                run: None,
            },
            plan_id: Some(1),
            notice: None,
        },
    );
    assert_eq!(dialog(&state).ticked_pane_ids(), vec!["w1:p3", "w1:p4"]);
    // Ticking a third refuses; unticking one frees a slot for a codex row.
    state.handle_input_bytes(b" ");
    assert!(dialog(&state)
        .notice
        .as_deref()
        .is_some_and(|notice| notice.contains("At most 2")));
    state.handle_input_bytes(b"jjj ");
    state.handle_input_bytes(b"kkk ");
    assert_eq!(dialog(&state).ticked_pane_ids(), vec!["w1:p0", "w1:p4"]);
}

#[test]
fn an_unanswered_plan_request_ends_as_not_supported() {
    // M8: an older server ignores the plan control.
    let (mut state, _) = open_dialog();
    let now = std::time::Instant::now();
    assert!(!state.tick_agent_restart(now));
    assert!(dialog(&state).loading);
    assert!(state.tick_agent_restart(now + std::time::Duration::from_secs(6)));
    assert!(!dialog(&state).loading);
    assert!(dialog(&state)
        .notice
        .as_deref()
        .is_some_and(|notice| notice.contains("does not support")));
    // Nothing is sent from a dialog without a plan.
    let sent = state.handle_input_bytes(b"\r");
    assert!(controls(&sent, crate::protocol::agent_restart::RUN_KIND).is_empty());
}

#[test]
fn rows_tick_with_the_mouse() {
    // L3: clicking a row toggles its tick.
    let (mut state, _) = open_dialog();
    state.receive_agent_restart(&ClientEndpointId::Local, plan_document());
    state.compose(106, 30).expect("dialog");
    let (rect, _) = state
        .hits
        .agent_restart_rows
        .iter()
        .find(|(_, index)| *index == 1)
        .copied()
        .expect("codex row hit area");
    let mut outcome = ClientShellInput::default();
    state.handle_mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: crossterm::event::KeyModifiers::NONE,
        },
        &mut outcome,
    );
    assert!(state.overlay.is_some(), "a row click keeps the dialog open");
    assert_eq!(dialog(&state).ticked_pane_ids(), vec!["w1:p1", "w1:p2"]);
}

#[test]
fn rows_show_current_eligibility_and_the_last_run_apart() {
    // L2: a pane restarted by the last run that is busy now reads busy, with the old
    // result labelled as such.
    let (mut state, _) = open_dialog();
    let mut document = plan_document();
    document.plan.run = Some(AgentRestartRunReport {
        active: false,
        started_at_ms: 5,
        finished_at_ms: Some(9),
        panes: vec![AgentRestartRunPane {
            pane_id: "w1:p3".into(),
            agent: "claude".into(),
            outcome: AgentRestartOutcome::Restarted,
            reason: Some(AgentRestartReason::Verified),
            error_code: None,
            exit_submit_id: None,
            resume_submit_id: None,
        }],
    });
    state.receive_agent_restart(&ClientEndpointId::Local, document);
    let row = dialog(&state).rows[2].clone();
    assert_eq!(
        dialog(&state).row_status(&row),
        "skip · busy (last run: restarted · resumed)"
    );
}
