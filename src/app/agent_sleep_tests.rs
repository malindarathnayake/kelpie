use super::*;
use crate::agent_resume::AgentSessionRef;
use crate::app::state::AppState;
use crate::detect::Agent;
use crate::events::AppEvent;
use crate::layout::PaneId;
use crate::terminal::{TerminalRuntime, TerminalState};

struct Fixture {
    app: App,
    pane: PaneId,
    terminal: TerminalId,
    path: std::path::PathBuf,
}

impl Fixture {
    fn checking(&mut self) {
        self.waking();
        let terminal = self.app.state.terminals.get_mut(&self.terminal).unwrap();
        terminal.sleep_generation = 0;
        terminal.sleeping_agent = None;
        terminal.detected_agent = Some(Agent::Codex);
        terminal.persisted_agent_session = None;
        terminal.sleep_phase = Some(SleepPhase::Checking {
            generation: 0,
            root: (u32::MAX, 1),
            frontend: (u32::MAX, 1),
            input_at_start: None,
            started_at_ms: crate::supervisor::now_ms(),
            deadline: Instant::now() + Duration::from_secs(30),
            session: None,
            cancelled: false,
            next_check_at: Instant::now(),
        });
    }

    fn new() -> Self {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        // Sleep is opt-in; these lifecycle tests need it on.
        app.agent_sleep_after_hours = 24;
        app.state = AppState::test_with_adversarial_identity_state();
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let terminal = app.state.workspaces[0].tabs[0]
            .terminal_id(pane)
            .unwrap()
            .clone();
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "kelpie-agent-sleep-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        let mut state = TerminalState::new(terminal.clone(), path.clone());
        let session_ref = AgentSessionRef::id("kept-conversation").unwrap();
        let resume_argv = crate::agent_resume::plan("kelpie:claude", "claude", &session_ref)
            .unwrap()
            .argv;
        state.sleeping_agent = Some(SleepingAgent {
            source: "kelpie:claude".into(),
            agent: "claude".into(),
            session_ref,
            resume_argv,
            slept_at_ms: 1,
            terminal_title: Some("Keep this conversation".into()),
            cleanup_processes: Vec::new(),
            protected_processes: Vec::new(),
            cleanup_uncertain: false,
            next_cleanup_scan: None,
            screen_text: "Last screen".into(),
        });
        state.persisted_agent_session = state.sleeping_agent.as_ref().unwrap().persisted_session();
        state.detected_agent = Some(Agent::Claude);
        state.state = AgentState::Idle;
        state.sleep_phase = Some(SleepPhase::Asleep);
        app.state.terminals.insert(terminal.clone(), state);
        app.session_writer = std::sync::Arc::new(std::sync::Mutex::new(
            crate::persist::SessionWriter::at_path_for_test(path.join("session.json")),
        ));
        app.policy.persist_session = true;
        Self {
            app,
            pane,
            terminal,
            path,
        }
    }

    fn waking(&mut self) {
        let (runtime, _rx) = TerminalRuntime::test_with_channel(80, 24);
        self.app
            .terminal_runtimes
            .insert(self.terminal.clone(), runtime);
        let terminal = self.app.state.terminals.get_mut(&self.terminal).unwrap();
        terminal.sleep_generation = 41;
        terminal.sleep_phase = Some(SleepPhase::Waking {
            generation: 41,
            verified: false,
            ready: false,
            deadline: Instant::now() + Duration::from_secs(30),
            started_at_ms: crate::supervisor::now_ms().saturating_sub(100),
        });
        self.app.has_agent_wakes = true;
    }

    fn report(&self, seq: u64, session: &str) -> AppEvent {
        AppEvent::AgentSessionReported {
            pane_id: self.pane,
            source: "kelpie:claude".into(),
            agent_label: "claude".into(),
            session_ref: Some(AgentSessionRef::id(session).unwrap()),
            seq: Some(seq),
            session_start_source: Some("resume".into()),
        }
    }

    fn tagged(&self, generation: u64, event: AppEvent) -> AppEvent {
        AppEvent::AgentSleepRuntime {
            terminal_id: self.terminal.clone(),
            generation,
            event: Box::new(event),
        }
    }
}

#[tokio::test]
async fn sleep_check_keymap_escape_cancels_without_fabricating_pty_input() {
    use crate::agent_sleep::{NativeResumeProbe, NativeResumeProbeStage};
    let now = Instant::now();
    for stage in [
        NativeResumeProbeStage::TypingKeymap {
            echo_after_seq: 2,
            enter_after: now,
            deadline: now + Duration::from_secs(5),
        },
        NativeResumeProbeStage::AwaitingKeymap {
            output_after_seq: 2,
            deadline: now + Duration::from_secs(5),
        },
        NativeResumeProbeStage::FilteringKeymap {
            output_after_seq: 2,
            deadline: now + Duration::from_secs(5),
        },
        NativeResumeProbeStage::ClosingKeymap {
            output_after_seq: 2,
            deadline: now + Duration::from_secs(5),
        },
        NativeResumeProbeStage::ClearingDisplay {
            output_after_seq: 2,
            deadline: now + Duration::from_secs(5),
        },
    ] {
        let mut f = Fixture::new();
        f.checking();
        let (runtime, mut input) = TerminalRuntime::test_with_channel(80, 24);
        let before = runtime.supervisor_activity().last_owner_input_ms();
        f.app.terminal_runtimes.insert(f.terminal.clone(), runtime);
        f.app
            .state
            .terminals
            .get_mut(&f.terminal)
            .unwrap()
            .sleep_probe = Some(NativeResumeProbe {
            generation: 0,
            owner_input_ms: before,
            baseline_status_blocks: 1,
            dimensions: (80, 24),
            observed_session: None,
            next_check_at: now,
            stage,
        });
        assert!(f.app.dismiss_agent_sleep_startup(&f.terminal));
        assert!(input.try_recv().is_err());
        assert_eq!(
            f.app
                .terminal_runtimes
                .get(&f.terminal)
                .unwrap()
                .supervisor_activity()
                .last_owner_input_ms(),
            before
        );
        assert!(matches!(
            f.app.state.terminals[&f.terminal].sleep_phase,
            Some(SleepPhase::Checking {
                cancelled: true,
                ..
            })
        ));
    }
}

#[tokio::test]
async fn sleep_check_escape_preserves_own_draft_evidence_without_repeated_visibility_repaints() {
    let mut f = Fixture::new();
    f.checking();
    let (runtime, mut input) = TerminalRuntime::test_with_channel(80, 24);
    f.app.terminal_runtimes.insert(f.terminal.clone(), runtime);
    let terminal = f.app.state.terminals.get_mut(&f.terminal).unwrap();
    terminal.sleep_probe = Some(crate::agent_sleep::NativeResumeProbe {
        generation: 0,
        owner_input_ms: None,
        baseline_status_blocks: 0,
        dimensions: (80, 24),
        observed_session: None,
        next_check_at: Instant::now(),
        stage: crate::agent_sleep::NativeResumeProbeStage::Typing {
            echo_after_seq: 1,
            enter_after: Instant::now(),
            deadline: Instant::now() + Duration::from_secs(5),
        },
    });
    assert!(f.app.dismiss_agent_sleep_startup(&f.terminal));
    assert_eq!(input.try_recv().unwrap().as_ref(), b"\x1b");
    let terminal = &f.app.state.terminals[&f.terminal];
    assert!(matches!(
        terminal.sleep_probe.unwrap().stage,
        crate::agent_sleep::NativeResumeProbeStage::Typing { .. }
    ));
    assert_eq!(
        terminal.sleep_probe.unwrap().owner_input_ms,
        f.app
            .terminal_runtimes
            .get(&f.terminal)
            .unwrap()
            .supervisor_activity()
            .last_owner_input_ms()
    );
    f.app.next_agent_sleep_check = Instant::now() + Duration::from_secs(60);
    assert!(!f
        .app
        .check_agent_sleep(Instant::now(), &HashSet::from([f.terminal.clone()])));
}

#[tokio::test]
async fn sleep_check_failure_never_stops_the_running_agent_or_creates_a_sleep_record() {
    let mut f = Fixture::new();
    f.checking();
    f.app.finish_agent_wakes();
    assert!(f.app.terminal_runtimes.get(&f.terminal).is_some());
    assert!(f.app.state.terminals[&f.terminal].sleeping_agent.is_none());
    assert!(f.app.state.terminals[&f.terminal].sleep_phase.is_none());
    assert_eq!(f.app.state.terminals[&f.terminal].sleep_generation, 0);
}

#[tokio::test]
async fn sleep_check_declines_misrouted_session_hooks_without_replacing_live_identity() {
    let mut f = Fixture::new();
    f.checking();
    let mut event = f.report(crate::supervisor::now_ms(), "different-native-thread");
    if let AppEvent::AgentSessionReported {
        source,
        agent_label,
        ..
    } = &mut event
    {
        *source = "kelpie:codex".into();
        *agent_label = "codex".into();
    }
    assert!(f.app.filter_agent_sleep_event(event).is_none());
    assert!(f.app.state.terminals[&f.terminal]
        .persisted_agent_session
        .is_none());
    assert!(f.app.terminal_runtimes.get(&f.terminal).is_some());
}

#[tokio::test]
async fn sleep_check_api_writes_cancel_and_return_retryable_busy_without_sending() {
    for method in [
        "pane.send_text",
        "pane.send_input",
        "pane.send_keys",
        "agent.submit",
    ] {
        let mut f = Fixture::new();
        f.checking();
        let pane = f.app.public_pane_id(0, f.pane).unwrap();
        let params = match method {
            "pane.send_text" => serde_json::json!({"pane_id":pane,"text":"hello"}),
            "pane.send_input" => serde_json::json!({"pane_id":pane,"data":"hello"}),
            "pane.send_keys" => serde_json::json!({"pane_id":pane,"keys":["Enter"]}),
            _ => {
                serde_json::json!({"target_ref":{"server_epoch":"test","pane_id":pane,"generation":0},"submit_id":"test","text":"hello"})
            }
        };
        let request = serde_json::from_value(
            serde_json::json!({"id":"check-input","method":method,"params":params}),
        )
        .unwrap();
        let result: serde_json::Value =
            serde_json::from_str(&f.app.handle_api_request(request)).unwrap();
        assert_eq!(result["error"]["code"], "agent_busy", "{method}: {result}");
        assert!(matches!(
            f.app.state.terminals[&f.terminal].sleep_phase,
            Some(SleepPhase::Checking {
                cancelled: true,
                ..
            })
        ));
        assert!(f.app.terminal_runtimes.get(&f.terminal).is_some());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[tokio::test]
async fn accepted_unchanged_native_identity_verifies_but_does_not_mark_runtime_ready() {
    let mut fixture = Fixture::new();
    fixture.waking();
    let before = fixture.app.state.terminals[&fixture.terminal]
        .persisted_agent_session
        .clone();
    let event = fixture.report(crate::supervisor::now_ms() * 1_000_000, "kept-conversation");
    fixture.app.handle_internal_event(event);
    let terminal = &fixture.app.state.terminals[&fixture.terminal];
    assert_eq!(terminal.persisted_agent_session, before);
    assert!(matches!(
        terminal.sleep_phase,
        Some(SleepPhase::Waking {
            verified: true,
            ready: false,
            ..
        })
    ));
    fixture.app.state.assert_invariants_for_test();
}

#[tokio::test]
async fn native_report_rejected_by_sequence_cannot_verify_wake() {
    let mut fixture = Fixture::new();
    fixture.waking();
    let seq = crate::supervisor::now_ms() * 1_000_000;
    let terminal = fixture
        .app
        .state
        .terminals
        .get_mut(&fixture.terminal)
        .unwrap();
    let session = terminal
        .sleeping_agent
        .as_ref()
        .unwrap()
        .session_ref
        .clone();
    assert!(terminal
        .set_agent_session_ref_for_session_start(
            "kelpie:claude".into(),
            "claude".into(),
            Some(session),
            Some(seq),
            Some("resume".into())
        )
        .is_some());
    let event = fixture.report(seq, "kept-conversation");
    fixture.app.handle_internal_event(event);
    assert!(matches!(
        fixture.app.state.terminals[&fixture.terminal].sleep_phase,
        Some(SleepPhase::Waking {
            verified: false,
            ..
        })
    ));
}

#[tokio::test]
async fn prelaunch_report_cannot_verify_even_when_its_sequence_is_new() {
    let mut fixture = Fixture::new();
    fixture.waking();
    let Some(SleepPhase::Waking { started_at_ms, .. }) =
        fixture.app.state.terminals[&fixture.terminal].sleep_phase
    else {
        panic!("waking");
    };
    let event = fixture.report((started_at_ms - 1) * 1_000_000, "kept-conversation");
    fixture.app.handle_internal_event(event);
    assert!(matches!(
        fixture.app.state.terminals[&fixture.terminal].sleep_phase,
        Some(SleepPhase::Waking {
            verified: false,
            ..
        })
    ));
}

#[tokio::test]
async fn stale_runtime_events_cannot_end_or_ready_a_new_wake() {
    let mut fixture = Fixture::new();
    fixture.waking();
    let died = AppEvent::PaneDied {
        pane_id: fixture.pane,
        exit_reason: crate::platform::ChildExitReason::Exited,
    };
    assert!(fixture.app.filter_agent_sleep_event(died).is_none());
    let stale = fixture.tagged(
        40,
        AppEvent::CodexPromptObserved {
            pane_id: fixture.pane,
            ready: true,
        },
    );
    assert!(fixture.app.filter_agent_sleep_event(stale).is_none());
    assert!(fixture
        .app
        .terminal_runtimes
        .get(&fixture.terminal)
        .is_some());
    assert!(matches!(
        fixture.app.state.terminals[&fixture.terminal].sleep_phase,
        Some(SleepPhase::Waking {
            verified: false,
            ready: false,
            ..
        })
    ));
    let current = fixture.tagged(
        41,
        AppEvent::CodexPromptObserved {
            pane_id: fixture.pane,
            ready: true,
        },
    );
    assert!(fixture.app.filter_agent_sleep_event(current).is_some());
    assert!(matches!(
        fixture.app.state.terminals[&fixture.terminal].sleep_phase,
        Some(SleepPhase::Waking {
            verified: false,
            ready: true,
            ..
        })
    ));
}

#[tokio::test]
async fn fresh_accepted_same_session_report_can_verify_wake_without_optional_start_reason() {
    let mut fixture = Fixture::new();
    fixture.waking();
    let mut report = fixture.report(crate::supervisor::now_ms() * 1_000_000, "kept-conversation");
    if let AppEvent::AgentSessionReported {
        session_start_source,
        ..
    } = &mut report
    {
        *session_start_source = None;
    }
    fixture.app.handle_internal_event(report);
    assert!(matches!(
        fixture.app.state.terminals[&fixture.terminal].sleep_phase,
        Some(SleepPhase::Waking {
            verified: true,
            ready: false,
            ..
        })
    ));
}

#[tokio::test]
async fn missing_start_reason_does_not_admit_stale_or_different_session_reports() {
    for different_id in [false, true] {
        let mut fixture = Fixture::new();
        fixture.waking();
        let started = match fixture.app.state.terminals[&fixture.terminal]
            .sleep_phase
            .unwrap()
        {
            SleepPhase::Waking { started_at_ms, .. } => started_at_ms,
            _ => unreachable!(),
        };
        let seq = if different_id {
            crate::supervisor::now_ms()
        } else {
            started - 1
        };
        let mut report = fixture.report(
            seq * 1_000_000,
            if different_id {
                "different-conversation"
            } else {
                "kept-conversation"
            },
        );
        if let AppEvent::AgentSessionReported {
            session_start_source,
            ..
        } = &mut report
        {
            *session_start_source = None;
        }
        fixture.app.handle_internal_event(report);
        let terminal = &fixture.app.state.terminals[&fixture.terminal];
        assert!(matches!(
            terminal.sleep_phase,
            Some(SleepPhase::Waking {
                verified: false,
                ..
            })
        ));
        assert_eq!(
            terminal.sleeping_agent.as_ref().unwrap().session_ref.value,
            "kept-conversation"
        );
    }
}

#[tokio::test]
async fn duplicate_native_conversation_blocks_wake_before_process_launch() {
    let mut fixture = Fixture::new();
    let other = fixture
        .app
        .state
        .terminals
        .keys()
        .find(|id| *id != &fixture.terminal)
        .unwrap()
        .clone();
    let session = fixture.app.state.terminals[&fixture.terminal]
        .persisted_agent_session
        .clone();
    fixture
        .app
        .state
        .terminals
        .get_mut(&other)
        .unwrap()
        .persisted_agent_session = session;
    let (runtime, _rx) = TerminalRuntime::test_with_channel(80, 24);
    fixture.app.terminal_runtimes.insert(other.clone(), runtime);
    assert!(fixture.app.wake_sleeping_agent(&fixture.terminal));
    assert!(fixture
        .app
        .terminal_runtimes
        .get(&fixture.terminal)
        .is_none());
    assert!(fixture.app.terminal_runtimes.get(&other).is_some());
    assert!(fixture.app.state.terminals[&fixture.terminal]
        .restore_error
        .as_deref()
        .unwrap()
        .contains("already running"));
}

#[tokio::test]
async fn known_live_cleanup_identity_blocks_a_duplicate_runtime_without_signaling() {
    let mut fixture = Fixture::new();
    let pid = std::process::id();
    let Some(token) = crate::platform::process_start_token(pid) else {
        return;
    };
    fixture
        .app
        .state
        .terminals
        .get_mut(&fixture.terminal)
        .unwrap()
        .sleeping_agent
        .as_mut()
        .unwrap()
        .cleanup_processes
        .push((pid, token));
    assert!(fixture.app.wake_sleeping_agent(&fixture.terminal));
    assert!(fixture
        .app
        .terminal_runtimes
        .get(&fixture.terminal)
        .is_none());
    assert!(fixture.app.state.terminals[&fixture.terminal]
        .restore_error
        .as_deref()
        .unwrap()
        .contains("have not stopped"));
}

#[tokio::test]
async fn every_failed_wake_path_durably_keeps_cleanup_uncertainty_and_session_identity() {
    for failure in ["exit", "mismatch", "timeout"] {
        let mut fixture = Fixture::new();
        fixture.waking();
        match failure {
            "exit" => {
                let event = fixture.tagged(
                    41,
                    AppEvent::PaneDied {
                        pane_id: fixture.pane,
                        exit_reason: crate::platform::ChildExitReason::Exited,
                    },
                );
                assert!(fixture.app.filter_agent_sleep_event(event).is_none());
            }
            "mismatch" => {
                let event = fixture.report(
                    crate::supervisor::now_ms() * 1_000_000,
                    "different-conversation",
                );
                assert!(fixture.app.filter_agent_sleep_event(event).is_none());
            }
            _ => {
                let terminal = fixture
                    .app
                    .state
                    .terminals
                    .get_mut(&fixture.terminal)
                    .unwrap();
                if let Some(SleepPhase::Waking {
                    generation,
                    verified,
                    ready,
                    started_at_ms,
                    ..
                }) = terminal.sleep_phase
                {
                    terminal.sleep_phase = Some(SleepPhase::Waking {
                        generation,
                        verified,
                        ready,
                        started_at_ms,
                        deadline: Instant::now() - Duration::from_secs(1),
                    });
                }
                fixture.app.finish_agent_wakes();
            }
        }
        assert!(
            fixture
                .app
                .terminal_runtimes
                .get(&fixture.terminal)
                .is_none(),
            "{failure}"
        );
        let terminal = &fixture.app.state.terminals[&fixture.terminal];
        assert_eq!(terminal.sleep_phase, Some(SleepPhase::Asleep));
        let saved = terminal.sleeping_agent.as_ref().unwrap();
        assert_eq!(saved.session_ref.value, "kept-conversation");
        // The in-memory test runtime has no OS root, so cleanup must not invent certainty.
        assert!(saved.cleanup_uncertain);
        let snapshot: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(fixture.path.join("session.json")).unwrap(),
        )
        .unwrap();
        let text = serde_json::to_string(&snapshot).unwrap();
        assert!(text.contains("\"cleanup_uncertain\":true"));
        assert!(text.contains("kept-conversation"));
        assert!(fixture.app.wake_sleeping_agent(&fixture.terminal));
        assert!(fixture
            .app
            .terminal_runtimes
            .get(&fixture.terminal)
            .is_none());
        assert!(fixture.app.state.terminals[&fixture.terminal]
            .restore_error
            .as_deref()
            .unwrap()
            .contains("manually in a new pane"));
        fixture.app.state.assert_invariants_for_test();
    }
}

#[tokio::test]
async fn failed_cleanup_checkpoint_retains_runtime_and_retries_cleanup_before_launch() {
    let mut fixture = Fixture::new();
    fixture.waking();
    let target = fixture.path.join("session.json");
    std::fs::create_dir(&target).unwrap();
    fixture
        .app
        .abort_agent_wake(&fixture.terminal, "Test resume failure.");
    assert!(fixture
        .app
        .terminal_runtimes
        .get(&fixture.terminal)
        .is_some());
    assert_eq!(
        fixture.app.state.terminals[&fixture.terminal].sleep_phase,
        Some(SleepPhase::Asleep)
    );
    assert!(fixture.app.state.terminals[&fixture.terminal]
        .restore_error
        .as_deref()
        .unwrap()
        .contains("runtime is retained"));
    std::fs::remove_dir(&target).unwrap();
    assert!(fixture.app.wake_sleeping_agent(&fixture.terminal));
    assert!(fixture
        .app
        .terminal_runtimes
        .get(&fixture.terminal)
        .is_none());
    assert!(target.is_file());
    assert!(fixture.app.state.terminals[&fixture.terminal]
        .sleeping_agent
        .is_some());
}

fn process(pid: u32, parent_pid: u32, start_token: u64) -> crate::platform::OwnedProcess {
    crate::platform::OwnedProcess {
        pid,
        parent_pid,
        start_token,
        argv: vec!["isolated-test-helper".into()],
    }
}

#[test]
fn cleanup_keeps_detached_children_and_new_descendants_after_the_root_exits() {
    let snapshot = capture_wake_cleanup(
        Some(10),
        &[(10, 100), (20, 200)],
        &[],
        |pid| (pid == 20).then_some(200),
        |_| false,
        |pid| {
            assert_eq!(pid, 20);
            Some(vec![process(20, 1, 200), process(30, 20, 300)])
        },
    );
    assert_eq!(snapshot.identities, vec![(10, 100), (20, 200), (30, 300)]);
    assert!(
        snapshot.uncertain,
        "an exited root may have unobserved reparented children"
    );
}

#[test]
fn cleanup_never_adopts_a_reused_root_or_descendant_pid() {
    let snapshot = capture_wake_cleanup(
        Some(10),
        &[(10, 100), (20, 200)],
        &[],
        |pid| Some(u64::from(pid) * 10 + 1),
        |_| true,
        |_| panic!("a reused process must not be inspected as an owned root"),
    );
    assert_eq!(snapshot.identities, vec![(10, 100), (20, 200)]);
    assert!(snapshot.uncertain);
}

#[test]
fn cleanup_inspection_failure_keeps_known_identities_and_reports_uncertainty() {
    let snapshot = capture_wake_cleanup(
        Some(10),
        &[(10, 100), (20, 200)],
        &[],
        |pid| (pid == 10).then_some(100),
        |_| true,
        |_| None,
    );
    assert_eq!(snapshot.identities, vec![(10, 100), (20, 200)]);
    assert!(snapshot.uncertain);
}

#[test]
fn cleanup_removes_shared_processes_from_old_unions_and_retains_their_protection() {
    let mut daemon = process(20, 10, 200);
    daemon.argv = vec![
        "codex".into(),
        "app-server".into(),
        "--managed-daemon".into(),
    ];
    let snapshot = capture_wake_cleanup(
        Some(10),
        &[(10, 100), (20, 200), (30, 300)],
        &[],
        |pid| Some(u64::from(pid) * 10),
        |_| true,
        |_| {
            Some(vec![
                process(10, 1, 100),
                daemon.clone(),
                process(30, 20, 300),
            ])
        },
    );
    assert_eq!(snapshot.identities, vec![(10, 100)]);
    assert_eq!(snapshot.protected, vec![(20, 200), (30, 300)]);
    let later = capture_wake_cleanup(
        Some(10),
        &snapshot.identities,
        &snapshot.protected,
        |pid| Some(u64::from(pid) * 10),
        |_| true,
        |_| Some(vec![process(10, 1, 100), process(30, 1, 300)]),
    );
    assert_eq!(later.identities, vec![(10, 100)]);
    assert_eq!(later.protected, snapshot.protected);
}

#[tokio::test]
async fn input_during_native_sleep_check_restarts_the_inactivity_interval() {
    let mut fixture = Fixture::new();
    fixture.waking();
    let current = crate::supervisor::now_ms();
    let terminal = fixture
        .app
        .state
        .terminals
        .get_mut(&fixture.terminal)
        .unwrap();
    terminal.sleep_phase = None;
    terminal.sleeping_agent = None;
    terminal.state = AgentState::Idle;
    terminal
        .idle_clock
        .observe(true, Some(1), current.saturating_sub(24 * 3_600_000));
    fixture
        .app
        .terminal_runtimes
        .get(&fixture.terminal)
        .unwrap()
        .supervisor_activity()
        .set_stamps_for_test(current, current - 1);
    fixture.app.codex_sleep_probe =
        Some(super::super::codex_sleep::PendingProbe::completed_for_test(
            super::super::codex_sleep::Clearance {
                terminal: fixture.terminal.clone(),
                root: (1, 1),
                backend: super::super::codex_sleep::Backend {
                    process: (1, 1),
                    executable: "/unused".into(),
                    socket: "/unused".into(),
                    socket_identity: Vec::new(),
                    registration: String::new(),
                },
                session: "saved".into(),
                owner_input: Some(1),
                quiet_before_ms: current,
                started: Instant::now(),
            },
            Ok(()),
        ));
    fixture.app.next_agent_sleep_check = Instant::now();
    fixture
        .app
        .check_agent_sleep(Instant::now(), &HashSet::new());
    let terminal = &fixture.app.state.terminals[&fixture.terminal];
    assert!(!terminal.idle_clock.due(24, current));
    assert!(terminal.sleeping_agent.is_none());
    assert!(fixture
        .app
        .terminal_runtimes
        .get(&fixture.terminal)
        .is_some());
}

#[tokio::test]
async fn waking_process_inspection_is_throttled_between_snapshots() {
    let mut fixture = Fixture::new();
    fixture.waking();
    fixture
        .app
        .state
        .terminals
        .get_mut(&fixture.terminal)
        .unwrap()
        .sleeping_agent
        .as_mut()
        .unwrap()
        .next_cleanup_scan = Some(Instant::now() + Duration::from_secs(1));
    assert!(!fixture.app.refresh_waking_cleanup(&fixture.terminal, false));
    assert!(
        !fixture.app.state.terminals[&fixture.terminal]
            .sleeping_agent
            .as_ref()
            .unwrap()
            .cleanup_uncertain
    );
    assert!(fixture.app.refresh_waking_cleanup(&fixture.terminal, true));
    assert!(
        fixture.app.state.terminals[&fixture.terminal]
            .sleeping_agent
            .as_ref()
            .unwrap()
            .cleanup_uncertain
    );
}

#[test]
fn only_claude_code_sleeps_outside_unix() {
    assert!(super::sleep_supported(Agent::Claude));
    for agent in [Agent::Codex, Agent::Cursor, Agent::Antigravity] {
        assert_eq!(super::sleep_supported(agent), cfg!(unix));
    }
}
