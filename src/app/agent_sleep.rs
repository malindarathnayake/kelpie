//! Server-owned sleep/wake lifecycle; rendering never starts or stops processes.
use super::App;
use crate::agent_sleep::{SleepPhase, SleepingAgent};
use crate::detect::AgentState;
use crate::terminal::TerminalId;
use std::collections::HashSet;
use std::time::{Duration, Instant};

fn next_runtime_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Debug, PartialEq, Eq)]
struct WakeCleanupSnapshot {
    identities: Vec<(u32, u64)>,
    protected: Vec<(u32, u64)>,
    uncertain: bool,
}

/// Previously observed descendants remain owned after their parent exits or they
/// detach. Never adopt a reused PID, and never equate an unreadable tree with an
/// empty tree. The adapters are arguments so failure cases need no live sessions.
fn capture_wake_cleanup(
    root: Option<u32>,
    known: &[(u32, u64)],
    protected: &[(u32, u64)],
    mut start_token: impl FnMut(u32) -> Option<u64>,
    mut exists: impl FnMut(u32) -> bool,
    mut tree: impl FnMut(u32) -> Option<Vec<crate::platform::OwnedProcess>>,
) -> WakeCleanupSnapshot {
    let mut protected = protected.to_vec();
    let mut identities = known.to_vec();
    let mut uncertain = root.is_none();
    let mut covered = HashSet::new();
    let roots = root.into_iter().chain(known.iter().map(|(pid, _)| *pid));
    for pid in roots {
        if covered.contains(&pid) {
            continue;
        }
        let expected = known
            .iter()
            .find(|(known_pid, _)| *known_pid == pid)
            .map(|(_, token)| *token);
        let Some(token) = start_token(pid) else {
            // A dead root can have already reparented unobserved children. Keep
            // inspecting every known surviving child, but retain that uncertainty.
            uncertain |= root == Some(pid) || exists(pid);
            continue;
        };
        if protected.contains(&(pid, token)) {
            covered.insert(pid);
            continue;
        }
        if expected.is_some_and(|expected| expected != token) {
            uncertain |= root == Some(pid);
            continue;
        }
        identities.push((pid, token));
        let Some(processes) = tree(pid) else {
            uncertain = true;
            continue;
        };
        if !processes
            .iter()
            .any(|process| process.pid == pid && process.start_token == token)
            || start_token(pid) != Some(token)
        {
            uncertain = true;
            continue;
        }
        protected = super::agent_sleep_helpers::protect_shared_tree(&processes, &protected);
        for process in processes {
            covered.insert(process.pid);
            if !protected.contains(&(process.pid, process.start_token)) {
                identities.push((process.pid, process.start_token));
            }
        }
    }
    identities.sort_unstable();
    identities.dedup();
    identities.retain(|identity| !protected.contains(identity));
    WakeCleanupSnapshot {
        identities,
        protected,
        uncertain,
    }
}

impl App {
    /// Input cancels a pending sleep even when it must wait for the local status
    /// query to finish. This never stops or replaces the existing runtime.
    pub(crate) fn cancel_agent_sleep_check(&mut self, id: &TerminalId) -> bool {
        let Some(terminal) = self.state.terminals.get_mut(id) else {
            return false;
        };
        let Some(SleepPhase::Checking { cancelled, .. }) = terminal.sleep_phase.as_mut() else {
            return false;
        };
        if !*cancelled {
            *cancelled = true;
            terminal.idle_clock = crate::agent_sleep::IdleClock::default();
        }
        true
    }

    /// Only an explicit owner Escape may reach an unverified resume. It lets the
    /// owner dismiss startup notices without replaying queued task text into them.
    pub(crate) fn dismiss_agent_sleep_startup(&mut self, id: &TerminalId) -> bool {
        let Some(terminal) = self.state.terminals.get(id) else {
            return false;
        };
        if matches!(terminal.sleep_phase, Some(SleepPhase::Checking { .. })) {
            self.cancel_agent_sleep_check(id);
            let Some(runtime) = self.terminal_runtimes.get(id) else {
                return false;
            };
            // The keymap picker has configurable Esc, despite its footer. Let
            // owned-modal recovery use its fixed Ctrl-C handler instead. It also
            // clears an exact pending /keymap draft without submitting it.
            let keymap_check = self.state.terminals.get(id).is_some_and(|terminal| {
                terminal.sleep_probe.is_some_and(|probe| {
                    matches!(
                        probe.stage,
                        crate::agent_sleep::NativeResumeProbeStage::TypingKeymap { .. }
                            | crate::agent_sleep::NativeResumeProbeStage::AwaitingKeymap { .. }
                            | crate::agent_sleep::NativeResumeProbeStage::FilteringKeymap { .. }
                            | crate::agent_sleep::NativeResumeProbeStage::ClosingKeymap { .. }
                            | crate::agent_sleep::NativeResumeProbeStage::ClearingDisplay { .. }
                    )
                })
            });
            runtime.supervisor_activity().trip_submit_fences();
            if !keymap_check
                && runtime
                    .try_send_bytes(bytes::Bytes::from_static(b"\x1b"))
                    .is_err()
            {
                return false;
            }
            if !keymap_check {
                runtime.supervisor_activity().record_owner_input();
            }
            if let Some(terminal) = self.state.terminals.get_mut(id) {
                let activity = runtime.supervisor_activity();
                // Esc may dismiss completion while leaving our /status draft.
                // Keep its ownership evidence, rebased only for this explicit Esc.
                if let Some(probe) = terminal.sleep_probe.as_mut() {
                    probe.owner_input_ms = activity.last_owner_input_ms();
                    probe.next_check_at = Instant::now();
                }
                if let Some(SleepPhase::Checking {
                    input_at_start,
                    next_check_at,
                    ..
                }) = terminal.sleep_phase.as_mut()
                {
                    *input_at_start = activity.last_input_ms_for_sleep();
                    *next_check_at = Instant::now();
                }
                terminal.restore_error = Some("Sleep cancelled. Returning to the agent; input is held until its composer is ready.".into());
            }
            return true;
        }
        let Some(SleepPhase::Waking {
            generation,
            verified,
            ready,
            started_at_ms,
            ..
        }) = terminal.sleep_phase
        else {
            return false;
        };
        let Some(runtime) = self.terminal_runtimes.get(id) else {
            return false;
        };
        runtime.supervisor_activity().trip_submit_fences();
        if runtime
            .try_send_bytes(bytes::Bytes::from_static(b"\x1b"))
            .is_err()
        {
            return false;
        }
        runtime.supervisor_activity().record_owner_input();
        if let Some(terminal) = self.state.terminals.get_mut(id) {
            terminal.sleep_phase = Some(SleepPhase::Waking {
                generation,
                verified,
                ready,
                started_at_ms,
                deadline: Instant::now() + Duration::from_secs(120),
            });
        }
        true
    }

    pub(crate) fn check_agent_sleep(
        &mut self,
        now: Instant,
        visible: &HashSet<TerminalId>,
    ) -> bool {
        let mut changed = false;
        // View changes wake immediately; expensive eligibility checks run once per minute.
        let waking: Vec<_> = visible
            .iter()
            .filter(|id| {
                self.state.terminals.get(*id).is_some_and(|t| {
                    t.sleep_phase == Some(SleepPhase::Asleep)
                        && (!self.last_sleep_visible.contains(*id) || t.restore_error.is_none())
                })
            })
            .cloned()
            .collect();
        self.last_sleep_visible = visible.clone();
        for id in visible {
            if self.state.terminals.get(id).is_some_and(|terminal| {
                matches!(
                    terminal.sleep_phase,
                    Some(SleepPhase::Checking {
                        cancelled: false,
                        ..
                    })
                )
            }) {
                changed |= self.cancel_agent_sleep_check(id);
            }
        }
        for id in waking {
            changed |= self.wake_sleeping_agent(&id);
        }
        if now < self.next_agent_sleep_check {
            return changed;
        }
        if let Some(pending) = self.codex_sleep_probe.as_ref() {
            let Some(result) = pending.poll() else {
                self.next_agent_sleep_check = now + Duration::from_millis(100);
                return changed;
            };
            let context = pending.context.clone();
            self.codex_sleep_probe = None;
            self.next_agent_sleep_check = now + Duration::from_secs(60);
            let current_input = self
                .terminal_runtimes
                .get(&context.terminal)
                .and_then(|runtime| runtime.supervisor_activity().last_input_ms_for_sleep());
            if let Some(terminal) =
                self.state
                    .terminals
                    .get_mut(&context.terminal)
                    .filter(|terminal| {
                        !matches!(terminal.sleep_phase, Some(SleepPhase::Checking { .. }))
                    })
            {
                terminal.idle_clock.observe(
                    terminal.state == AgentState::Idle && !visible.contains(&context.terminal),
                    current_input.max(terminal.last_state_change_ms),
                    crate::supervisor::now_ms(),
                );
            }
            if result.is_ok()
                && !visible.contains(&context.terminal)
                && self
                    .state
                    .terminals
                    .get(&context.terminal)
                    .is_some_and(|terminal| {
                        terminal.state == AgentState::Idle
                            && !matches!(
                                terminal.sleep_phase,
                                Some(SleepPhase::Checking {
                                    cancelled: true,
                                    ..
                                })
                            )
                            && terminal
                                .idle_clock
                                .due(self.agent_sleep_after_hours, crate::supervisor::now_ms())
                    })
            {
                self.codex_sleep_clearance = Some(context.clone());
                changed |= self.sleep_idle_agent(&context.terminal, crate::supervisor::now_ms());
                self.codex_sleep_clearance = None;
                // A changed daemon makes that call start a replacement check. This
                // attempt ends below, so the replacement must not outlive it.
                self.codex_sleep_probe = None;
            } else if let Err(reason) = result {
                tracing::debug!(terminal = %context.terminal, %reason, "agent stays awake: native idle check declined");
            }
            // The check typed a status query into the agent. If it did not end in
            // sleep, wait a full inactivity interval before typing another one.
            if let Some(terminal) = self
                .state
                .terminals
                .get_mut(&context.terminal)
                .filter(|terminal| terminal.sleeping_agent.is_none())
            {
                terminal.idle_clock = crate::agent_sleep::IdleClock::default();
            }
            // The frontend query has already returned to a clean composer.
            if let Some(terminal) =
                self.state
                    .terminals
                    .get_mut(&context.terminal)
                    .filter(|terminal| {
                        matches!(
                            terminal.sleep_phase,
                            Some(SleepPhase::Checking {
                                session: Some(_),
                                ..
                            })
                        )
                    })
            {
                terminal.sleep_phase = None;
                terminal.sleep_probe = None;
                changed = true;
            }
            return changed;
        }
        self.next_agent_sleep_check = now + Duration::from_secs(60);
        let now_ms = crate::supervisor::now_ms();
        let mut candidates = Vec::new();
        for (id, terminal) in &mut self.state.terminals {
            if terminal.sleeping_agent.is_some() {
                continue;
            }
            if let Some(SleepPhase::Checking {
                session, cancelled, ..
            }) = terminal.sleep_phase
            {
                if session.is_some() && !cancelled {
                    // An identity check already in flight goes first: it has a
                    // short deadline, and a fresh attempt on another pane can wait.
                    candidates.insert(0, id.clone());
                }
                continue;
            }
            let input = self
                .terminal_runtimes
                .get(id)
                .and_then(|r| r.supervisor_activity().last_input_ms_for_sleep());
            let idle = terminal.state == AgentState::Idle && !visible.contains(id);
            terminal
                .idle_clock
                .observe(idle, input.max(terminal.last_state_change_ms), now_ms);
            if terminal
                .idle_clock
                .due(self.agent_sleep_after_hours, now_ms)
            {
                candidates.push(id.clone());
            }
        }
        // One transition per check bounds disk writes and process shutdown latency.
        for id in candidates {
            let still_due = self.state.terminals.get(&id).is_some_and(|terminal| {
                terminal
                    .idle_clock
                    .due(self.agent_sleep_after_hours, now_ms)
            });
            if !still_due {
                // The setting was turned off or lengthened while an identity
                // check was in flight; the earlier clearance no longer applies.
                changed |= self.cancel_agent_sleep_check(&id);
                continue;
            }
            if self.sleep_idle_agent(&id, now_ms) {
                changed = true;
                break;
            }
            let abandoned = self.codex_sleep_probe.is_none()
                && self.state.terminals.get(&id).is_some_and(|terminal| {
                    matches!(
                        terminal.sleep_phase,
                        Some(SleepPhase::Checking {
                            session: Some(_),
                            cancelled: false,
                            ..
                        })
                    )
                });
            if abandoned {
                // The verified check could not continue and nothing will report
                // back, so release it now instead of holding input until timeout.
                changed |= self.cancel_agent_sleep_check(&id);
                continue;
            }
            if self.codex_sleep_probe.is_some()
                || self
                    .state
                    .terminals
                    .get(&id)
                    .is_some_and(|t| t.sleep_phase.is_some())
            {
                break;
            }
            // Nothing was started for this terminal. Inspecting it again on every
            // check would repeat the process snapshots for no new information.
            if let Some(terminal) = self.state.terminals.get_mut(&id) {
                terminal.idle_clock.defer(now_ms);
            }
        }
        changed
    }

    fn sleep_idle_agent(&mut self, id: &TerminalId, now_ms: u64) -> bool {
        if self.agent_restart_reserves_terminal(id) {
            return false;
        }
        let Some(terminal) = self.state.terminals.get(id) else {
            return false;
        };
        let Some(agent) = terminal.effective_known_agent() else {
            return false;
        };
        if !sleep_supported(agent) {
            return false;
        }
        let Some(profile) = crate::supervisor::profile::profile_for(agent) else {
            return false;
        };
        let Some(runtime) = self.terminal_runtimes.get(id) else {
            return false;
        };
        let Some(shell_pid) = runtime.child_pid() else {
            return false;
        };
        let cwd = runtime
            .cwd_for_persistence()
            .unwrap_or_else(|| terminal.cwd.clone());
        let content_seq = runtime.content_seq();
        let input = runtime.supervisor_activity().last_owner_input_ms();
        let any_input = runtime.supervisor_activity().last_input_ms_for_sleep();
        let output = runtime.supervisor_activity().last_output_ms();
        let text = runtime.recent_text_snapshot(24).text;
        let state = crate::detect::detect_agent_with_osc(
            Some(agent),
            &text,
            &runtime.agent_osc_title(),
            &runtime.agent_osc_progress(),
        );
        if state.state != AgentState::Idle
            || state.skip_state_update
            || state.visible_working
            || state.visible_blocker
        {
            return false;
        }
        let ansi = runtime.screen_bottom_styled_ansi(24);
        if crate::supervisor::draft::derive_draft(
            ansi.as_deref(),
            Some(profile),
            false,
            input,
            output,
        ) != crate::api::schema::supervisor::DraftState::Clean
        {
            return false;
        }
        let Some(ownership) =
            super::agent_sleep_helpers::owned_idle_processes(shell_pid, agent, &cwd)
        else {
            return false;
        };
        let session = if agent == crate::detect::Agent::Codex {
            match terminal.sleep_phase {
                None => {
                    let Some(root) = ownership
                        .exclusive
                        .iter()
                        .find(|(pid, _)| *pid == shell_pid)
                        .copied()
                    else {
                        return false;
                    };
                    runtime.supervisor_activity().trip_submit_fences();
                    if let Some(terminal) = self.state.terminals.get_mut(id) {
                        terminal.sleep_probe = None;
                        terminal.restore_error = None;
                        terminal.sleep_phase = Some(SleepPhase::Checking {
                            generation: terminal.sleep_generation,
                            root,
                            frontend: ownership.frontend,
                            input_at_start: any_input,
                            started_at_ms: now_ms,
                            deadline: Instant::now() + Duration::from_secs(30),
                            session: None,
                            cancelled: false,
                            next_check_at: Instant::now(),
                        });
                    }
                    self.has_agent_wakes = true;
                    return false;
                }
                Some(SleepPhase::Checking {
                    root,
                    frontend,
                    session: Some(session),
                    cancelled: false,
                    input_at_start,
                    deadline,
                    ..
                }) if input_at_start == any_input
                    && Instant::now() < deadline
                    && ownership.exclusive.contains(&root)
                    && ownership.frontend == frontend =>
                {
                    std::str::from_utf8(&session)
                        .ok()
                        .and_then(crate::agent_resume::AgentSessionRef::id)
                        .map(|s| ("kelpie:codex".to_owned(), "codex".to_owned(), s))
                }
                _ => return false,
            }
        } else {
            terminal
                .hook_authority
                .as_ref()
                .and_then(|a| {
                    a.session_ref
                        .as_ref()
                        .map(|s| (a.source.clone(), a.agent_label.clone(), s.clone()))
                })
                .or_else(|| {
                    terminal
                        .persisted_agent_session
                        .as_ref()
                        .map(|s| (s.source.clone(), s.agent.clone(), s.session_ref.clone()))
                })
        };
        let Some((source, agent_label, session_ref)) = session else {
            return false;
        };
        if agent_label != crate::detect::agent_label(agent) {
            return false;
        }
        let Some(plan) = crate::agent_resume::plan(&source, &agent_label, &session_ref) else {
            return false;
        };
        if let Some(backend) = ownership.backend.as_ref() {
            let Some(root_identity) = ownership
                .exclusive
                .iter()
                .find(|(pid, _)| *pid == shell_pid)
                .copied()
            else {
                return false;
            };
            let cleared = self
                .codex_sleep_clearance
                .as_ref()
                .is_some_and(|clearance| {
                    clearance.terminal == *id
                        && clearance.root == root_identity
                        && clearance.backend == *backend
                        && clearance.session == session_ref.value
                        && clearance.owner_input == any_input
                        && clearance.started.elapsed() < super::codex_sleep::PROBE_TIMEOUT
                });
            if !cleared {
                if self.codex_sleep_probe.is_none() {
                    let context = super::codex_sleep::Clearance {
                        terminal: id.clone(),
                        root: root_identity,
                        backend: backend.clone(),
                        session: session_ref.value.clone(),
                        owner_input: any_input,
                        quiet_before_ms: match terminal.sleep_phase {
                            Some(SleepPhase::Checking { started_at_ms, .. }) => started_at_ms,
                            _ => now_ms,
                        },
                        started: Instant::now(),
                    };
                    match super::codex_sleep::PendingProbe::start(context) {
                        Ok(probe) => {
                            self.codex_sleep_probe = Some(probe);
                            self.next_agent_sleep_check =
                                Instant::now() + Duration::from_millis(100);
                        }
                        Err(error) => {
                            tracing::debug!(%error, "agent stays awake: native idle check unavailable");
                            // No worker will report back, so end the verified
                            // identity check through its normal recovery path.
                            self.cancel_agent_sleep_check(id);
                        }
                    }
                }
                return false;
            }
        }
        let identities = ownership.exclusive.clone();
        let mut screen = runtime.recent_unwrapped_text_snapshot(120).text;
        if screen.len() > 32_768 {
            let mut start = screen.len() - 32_768;
            while !screen.is_char_boundary(start) {
                start += 1;
            }
            screen = screen[start..].to_owned();
        }
        let record = SleepingAgent {
            source,
            agent: agent_label,
            session_ref,
            resume_argv: plan.argv,
            slept_at_ms: now_ms,
            screen_text: screen,
            terminal_title: terminal.terminal_title.clone(),
            cleanup_processes: identities.clone(),
            protected_processes: ownership.protected.clone(),
            cleanup_uncertain: false,
            next_cleanup_scan: None,
        };
        let Some(terminal) = self.state.terminals.get_mut(id) else {
            return false;
        };
        terminal.cwd = cwd;
        terminal.sleeping_agent = Some(record);
        if let Err(error) = self.checkpoint_agent_sleep() {
            if let Some(terminal) = self.state.terminals.get_mut(id) {
                terminal.sleeping_agent = None;
            }
            tracing::warn!(%error, "agent stays awake: sleep checkpoint failed");
            return false;
        }
        // Input/output may have arrived while the durable checkpoint was written.
        let unchanged = self.terminal_runtimes.get(id).is_some_and(|r| {
            r.content_seq() == content_seq
                && r.supervisor_activity().last_owner_input_ms() == input
                && r.supervisor_activity().last_input_ms_for_sleep() == any_input
        }) && super::agent_sleep_helpers::identities_still_match(
            shell_pid, &ownership,
        ) && ownership.backend.as_ref().is_none_or(|backend| {
            self.codex_sleep_clearance
                .as_ref()
                .is_some_and(|clearance| {
                    clearance.backend == *backend
                        && clearance.started.elapsed() < super::codex_sleep::PROBE_TIMEOUT
                })
        });
        if !unchanged {
            if let Some(terminal) = self.state.terminals.get_mut(id) {
                terminal.sleeping_agent = None;
            }
            self.schedule_session_save();
            return false;
        }
        if let Some(terminal) = self.state.terminals.get_mut(id) {
            terminal.sleep_generation = next_runtime_generation();
            terminal.sleep_phase = Some(SleepPhase::Asleep);
        }
        if let Some(runtime) = self.terminal_runtimes.remove(id) {
            runtime.shutdown_for_agent_sleep();
        }
        let remaining =
            !super::agent_sleep_helpers::finish_owned_cleanup(&identities, &ownership.protected);
        if let Some(terminal) = self.state.terminals.get_mut(id) {
            if remaining {
                terminal.restore_error = Some("Agent sleep could not stop every owned process. Keep this conversation saved and retry after those processes exit.".into());
            }
            terminal.revision = terminal.revision.saturating_add(1);
        }
        self.schedule_session_save();
        tracing::info!(terminal = %id, processes = identities.len(), remaining, "agent entered sleep");
        true
    }

    pub(crate) fn wake_sleeping_agent(&mut self, id: &TerminalId) -> bool {
        let Some(terminal) = self.state.terminals.get(id) else {
            return false;
        };
        if terminal.sleep_phase != Some(SleepPhase::Asleep) {
            return false;
        }
        if self.terminal_runtimes.get(id).is_some() {
            // A failed durable cleanup checkpoint deliberately kept this runtime.
            // A later reopen retries saving and cleanup before another launch.
            self.abort_agent_wake(
                id,
                "The previous resume failed. Reopen this pane after cleanup finishes to retry.",
            );
            return true;
        }
        let Some(saved) = terminal.sleeping_agent.clone() else {
            return false;
        };
        if saved.cleanup_uncertain {
            if let Some(t) = self.state.terminals.get_mut(id) {
                t.restore_error = Some(uncertain_cleanup_message(&saved));
            }
            return true;
        }
        if !super::agent_sleep_helpers::live_exclusive_identities(
            &saved.cleanup_processes,
            &saved.protected_processes,
        )
        .is_empty()
        {
            if let Some(t) = self.state.terminals.get_mut(id) {
                t.restore_error = Some("The previous agent or tool processes have not stopped. This conversation stays saved until cleanup finishes.".into());
            }
            return true;
        }
        let cwd = terminal.cwd.clone();
        let generation = next_runtime_generation();
        let started_at_ms = crate::supervisor::now_ms();
        let canonical = saved
            .persisted_session()
            .and_then(|s| crate::agent_resume::plan(&s.source, &s.agent, &s.session_ref));
        if canonical
            .as_ref()
            .is_none_or(|plan| plan.argv != saved.resume_argv)
        {
            if let Some(t) = self.state.terminals.get_mut(id) {
                t.restore_error = Some("The saved resume information is invalid. The conversation is retained and no command was started.".into());
            }
            return true;
        }
        let Some((ws_idx, pane_id)) =
            self.state
                .workspaces
                .iter()
                .enumerate()
                .find_map(|(w, ws)| {
                    ws.tabs.iter().find_map(|tab| {
                        tab.panes.iter().find_map(|(p, pane)| {
                            (&pane.attached_terminal_id == id).then_some((w, *p))
                        })
                    })
                })
        else {
            return false;
        };
        if !cwd.is_dir() {
            if let Some(terminal) = self.state.terminals.get_mut(id) {
                terminal.restore_error = Some(
                    "The saved directory is unavailable. Restore it to resume this conversation."
                        .into(),
                );
            }
            return true;
        }
        // Never open a second live copy of the same native conversation.
        let duplicate =
            self.state.terminals.iter().any(|(other_id, t)| {
                other_id != id
                    && self.terminal_runtimes.get(other_id).is_some()
                    && (t.persisted_agent_session.as_ref().is_some_and(|s| {
                        s.agent == saved.agent && s.session_ref == saved.session_ref
                    }) || t.hook_authority.as_ref().is_some_and(|a| {
                        a.agent_label == saved.agent
                            && a.session_ref.as_ref() == Some(&saved.session_ref)
                    }))
            });
        if duplicate {
            if let Some(terminal) = self.state.terminals.get_mut(id) {
                terminal.restore_error = Some("This conversation is already running in another pane. Close that copy before resuming here.".into());
            }
            return true;
        }
        let Some(env) = self.pane_launch_env(ws_idx, pane_id, Vec::new()) else {
            return false;
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(256);
        let outer = self.event_tx.clone();
        let event_id = id.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if outer
                    .send(crate::events::AppEvent::AgentSleepRuntime {
                        terminal_id: event_id.clone(),
                        generation,
                        event: Box::new(event),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let area = self.state.view.terminal_area;
        let result = crate::terminal::TerminalRuntime::spawn_argv_command(
            pane_id,
            area.height.max(24),
            area.width.max(80),
            cwd,
            &saved.resume_argv,
            &env,
            crate::pane::AgentDetection::Enabled,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.pane_host_terminal_appearance(),
            tx,
            self.render_notify.clone(),
            self.render_dirty.clone(),
        );
        match result {
            Ok(runtime) => {
                self.terminal_runtimes.insert(id.clone(), runtime);
                if let Some(t) = self.state.terminals.get_mut(id) {
                    t.sleep_probe = None;
                    t.sleep_generation = generation;
                    t.sleep_phase = Some(SleepPhase::Waking {
                        generation,
                        verified: false,
                        ready: false,
                        deadline: Instant::now() + Duration::from_secs(120),
                        started_at_ms,
                    });
                    t.state = AgentState::Unknown;
                    t.respawn_shell_on_exit = true;
                    t.restore_error = None;
                    if let Some(saved) = t.sleeping_agent.as_mut() {
                        saved.cleanup_processes.clear();
                        saved.next_cleanup_scan = None;
                    }
                }
                self.has_agent_wakes = true;
                self.next_agent_sleep_check = self
                    .next_agent_sleep_check
                    .min(Instant::now() + Duration::from_secs(30));
                if let Err(error) = self.track_waking_cleanup(id, true) {
                    self.abort_agent_wake(
                        id,
                        &format!("Could not save the resumed agent's cleanup state: {error}"),
                    );
                }
            }
            Err(error) => {
                if let Some(t) = self.state.terminals.get_mut(id) {
                    t.restore_error =
                        Some(format!("Could not resume the saved conversation: {error}"));
                }
            }
        }
        true
    }

    /// Retain the complete observed ownership union, not merely the latest tree:
    /// previously seen children may have detached since the preceding snapshot.
    fn refresh_waking_cleanup(&mut self, id: &TerminalId, force: bool) -> bool {
        let Some(terminal) = self.state.terminals.get(id) else {
            return false;
        };
        let Some(saved) = terminal.sleeping_agent.as_ref() else {
            return false;
        };
        let now = Instant::now();
        if !force && saved.next_cleanup_scan.is_some_and(|next| now < next) {
            return false;
        }
        let root = self
            .terminal_runtimes
            .get(id)
            .and_then(|runtime| runtime.child_pid());
        let captured = capture_wake_cleanup(
            root,
            &saved.cleanup_processes,
            &super::agent_sleep_helpers::current_shared_protection(&saved.protected_processes),
            crate::platform::process_start_token,
            crate::platform::process_exists,
            crate::platform::owned_process_tree,
        );
        let Some(saved) = self
            .state
            .terminals
            .get_mut(id)
            .and_then(|terminal| terminal.sleeping_agent.as_mut())
        else {
            return false;
        };
        let changed = saved.cleanup_processes != captured.identities
            || saved.protected_processes != captured.protected
            || (!saved.cleanup_uncertain && captured.uncertain);
        saved.cleanup_processes = captured.identities;
        saved.protected_processes = captured.protected;
        saved.cleanup_uncertain |= captured.uncertain;
        saved.next_cleanup_scan = Some(now + Duration::from_secs(1));
        changed
    }

    fn track_waking_cleanup(&mut self, id: &TerminalId, force: bool) -> Result<(), String> {
        if self.refresh_waking_cleanup(id, force) {
            self.checkpoint_agent_sleep()?;
        }
        Ok(())
    }

    fn abort_agent_wake(&mut self, id: &TerminalId, reason: &str) {
        let Some(terminal) = self.state.terminals.get_mut(id) else {
            return;
        };
        if terminal.sleeping_agent.is_none() {
            return;
        }
        terminal.sleep_phase = Some(SleepPhase::Asleep);
        terminal.sleep_probe = None;
        terminal.restore_error = Some(reason.to_owned());
        terminal.revision = terminal.revision.saturating_add(1);
        // A rejected lifecycle event is consumed before normal headless forwarding.
        // Wake the renderer explicitly so its retained conversation/error is visible.
        self.render_dirty.request_generic();
        self.render_notify.notify_one();
        self.refresh_waking_cleanup(id, true);
        // A checkpoint can take time while startup is still creating helpers.
        // Reinspect before terminating and save every newly discovered identity.
        let mut stable = false;
        for _ in 0..3 {
            if let Err(error) = self.checkpoint_agent_sleep() {
                if let Some(terminal) = self.state.terminals.get_mut(id) {
                    terminal.restore_error = Some(format!("{reason} Cleanup could not be saved: {error}. The previous runtime is retained; reopen this pane to retry cleanup."));
                }
                self.schedule_session_save();
                return;
            }
            if !self.refresh_waking_cleanup(id, true) {
                stable = true;
                break;
            }
        }
        if !stable {
            if let Some(saved) = self
                .state
                .terminals
                .get_mut(id)
                .and_then(|terminal| terminal.sleeping_agent.as_mut())
            {
                saved.cleanup_uncertain = true;
            }
            if let Err(error) = self.checkpoint_agent_sleep() {
                if let Some(terminal) = self.state.terminals.get_mut(id) {
                    terminal.restore_error = Some(format!("{reason} Cleanup could not be saved: {error}. The previous runtime is retained; reopen this pane to retry cleanup."));
                }
                self.schedule_session_save();
                return;
            }
        }
        let Some(saved) = self
            .state
            .terminals
            .get(id)
            .and_then(|terminal| terminal.sleeping_agent.clone())
        else {
            return;
        };
        if let Some(runtime) = self.terminal_runtimes.remove(id) {
            runtime.shutdown_for_agent_sleep();
        }
        let complete = super::agent_sleep_helpers::finish_owned_cleanup(
            &saved.cleanup_processes,
            &saved.protected_processes,
        );
        if let Some(terminal) = self.state.terminals.get_mut(id) {
            terminal.restore_error = Some(if saved.cleanup_uncertain {
                format!("{reason} {}", uncertain_cleanup_message(&saved))
            } else if !complete {
                format!("{reason} Some previous tool processes are still running. Automatic resume will wait until they exit.")
            } else {
                reason.to_owned()
            });
        }
        self.schedule_session_save();
    }

    /// Reject late lifecycle events from the pre-sleep runtime. Native session reports
    /// use their existing API validation and are checked against the saved identity here.
    pub(crate) fn filter_agent_sleep_event(
        &mut self,
        event: crate::events::AppEvent,
    ) -> Option<crate::events::AppEvent> {
        use crate::events::AppEvent;
        let (event, tagged) = match event {
            AppEvent::AgentSleepRuntime {
                terminal_id,
                generation,
                event,
            } => {
                let valid = self
                    .state
                    .terminals
                    .get(&terminal_id)
                    .is_some_and(|t| t.sleep_generation == generation)
                    && self.terminal_runtimes.get(&terminal_id).is_some();
                if !valid {
                    return None;
                }
                (*event, true)
            }
            event => (event, false),
        };
        let runtime_pane = match &event {
            AppEvent::PaneDied { pane_id, .. }
            | AppEvent::StateChanged { pane_id, .. }
            | AppEvent::AgentProcessDetected { pane_id, .. }
            | AppEvent::CodexPromptObserved { pane_id, .. }
            | AppEvent::ReportedAgentShellReturned { pane_id, .. }
            | AppEvent::TerminalCwdReported { pane_id, .. } => Some(*pane_id),
            _ => None,
        };
        if let Some(pane_id) = runtime_pane {
            let id = self
                .find_pane(pane_id)
                .and_then(|(w, _)| {
                    self.state.workspaces[w]
                        .tabs
                        .iter()
                        .find_map(|t| t.terminal_id(pane_id))
                })
                .cloned();
            if let Some(id) = id {
                if matches!(
                    &event,
                    AppEvent::StateChanged {
                        state: AgentState::Working | AgentState::Blocked,
                        ..
                    }
                ) {
                    self.cancel_agent_sleep_check(&id);
                }
                if !tagged
                    && self
                        .state
                        .terminals
                        .get(&id)
                        .is_some_and(|t| t.sleep_generation > 0)
                {
                    return None;
                }
                let ready = matches!(
                    &event,
                    AppEvent::CodexPromptObserved { ready: true, .. }
                        | AppEvent::StateChanged {
                            state: AgentState::Idle,
                            visible_blocker: false,
                            visible_working: false,
                            process_exited: false,
                            ..
                        }
                );
                if ready && tagged {
                    if let Some(t) = self.state.terminals.get_mut(&id) {
                        if t.sleep_probe.is_some() {
                            return Some(event);
                        }
                        if let Some(SleepPhase::Waking {
                            generation,
                            verified,
                            deadline,
                            started_at_ms,
                            ..
                        }) = t.sleep_phase
                        {
                            t.sleep_phase = Some(SleepPhase::Waking {
                                generation,
                                verified,
                                ready: true,
                                deadline,
                                started_at_ms,
                            });
                        }
                    }
                }
                if matches!(event, AppEvent::PaneDied { .. })
                    && self
                        .state
                        .terminals
                        .get(&id)
                        .is_some_and(|t| t.sleeping_agent.is_some())
                {
                    self.abort_agent_wake(
                        &id,
                        "The agent exited before the saved conversation was ready.",
                    );
                    return None;
                }
            }
        }
        if let AppEvent::AgentSessionReported {
            pane_id,
            source,
            agent_label,
            session_ref,
            session_start_source,
            seq,
        } = &event
        {
            let id = self
                .find_pane(*pane_id)
                .and_then(|(w, _)| {
                    self.state.workspaces[w]
                        .tabs
                        .iter()
                        .find_map(|t| t.terminal_id(*pane_id))
                })
                .cloned();
            if let Some(id) = id {
                if let Some(t) = self.state.terminals.get_mut(&id) {
                    if let (Some(saved), Some(SleepPhase::Waking { started_at_ms, .. })) =
                        (&t.sleeping_agent, t.sleep_phase)
                    {
                        if source == &saved.source
                            && agent_label == &saved.agent
                            && crate::agent_sleep::report_is_fresh(
                                *seq,
                                started_at_ms,
                                crate::supervisor::now_ms(),
                            )
                            && matches!(session_start_source.as_deref(), Some("startup" | "resume"))
                            && session_ref.as_ref() != Some(&saved.session_ref)
                        {
                            self.abort_agent_wake(&id, "The agent opened a different conversation. Your saved conversation is retained; no input was sent.");
                            return None;
                        }
                    } else if t.sleep_phase == Some(SleepPhase::Asleep)
                        || matches!(t.sleep_phase, Some(SleepPhase::Checking { .. }))
                    {
                        return None;
                    }
                }
            }
        }
        let hook_pane = match &event {
            AppEvent::HookStateReported { pane_id, .. }
            | AppEvent::HookAuthorityCleared { pane_id, .. }
            | AppEvent::HookAgentReleased { pane_id, .. }
            | AppEvent::AgentResumeReported { pane_id, .. } => Some(*pane_id),
            _ => None,
        };
        if let Some(pane) = hook_pane {
            if matches!(
                &event,
                AppEvent::HookStateReported {
                    state: AgentState::Working | AgentState::Blocked | AgentState::Unknown,
                    ..
                }
            ) {
                let terminal = self
                    .find_pane(pane)
                    .and_then(|(w, _)| {
                        self.state.workspaces[w]
                            .tabs
                            .iter()
                            .find_map(|t| t.terminal_id(pane))
                    })
                    .cloned();
                if let Some(id) = terminal {
                    self.cancel_agent_sleep_check(&id);
                }
            }
            let asleep = self
                .find_pane(pane)
                .and_then(|(w, _)| {
                    self.state.workspaces[w]
                        .tabs
                        .iter()
                        .find_map(|t| t.terminal_id(pane))
                })
                .and_then(|id| self.state.terminals.get(id))
                .is_some_and(|t| {
                    matches!(
                        t.sleep_phase,
                        Some(SleepPhase::Asleep | SleepPhase::Waking { .. })
                    )
                });
            if asleep && !tagged {
                return None;
            }
        }
        Some(event)
    }

    pub(crate) fn finish_agent_wakes(&mut self) -> bool {
        if !self.has_agent_wakes {
            return false;
        }
        let (mut changed, errors) = self.advance_native_resume_probes();
        for (id, error) in errors {
            if self.cancel_agent_sleep_check(&id) {
                if let Some(terminal) = self.state.terminals.get_mut(&id) {
                    let message = format!("Conversation check paused: {error} Press Esc to return to the agent. Input is held.");
                    changed |= terminal.restore_error.as_ref() != Some(&message);
                    if terminal.restore_error.as_ref() != Some(&message) {
                        tracing::info!(terminal = %id, reason = %error, "agent stays awake: conversation check declined");
                    }
                    terminal.restore_error = Some(message);
                }
            } else {
                self.abort_agent_wake(&id, &error);
                changed = true;
            }
        }
        let waking: Vec<_> = self
            .state
            .terminals
            .iter()
            .filter_map(|(id, terminal)| {
                (matches!(terminal.sleep_phase, Some(SleepPhase::Waking { .. }))
                    && !(matches!(
                        terminal.sleep_phase,
                        Some(SleepPhase::Waking {
                            verified: true,
                            ready: true,
                            ..
                        })
                    ) && terminal.state == AgentState::Idle
                        && terminal.sleep_probe.is_none()))
                .then_some(id.clone())
            })
            .collect();
        for id in waking {
            if let Err(error) = self.track_waking_cleanup(&id, false) {
                self.abort_agent_wake(
                    &id,
                    &format!("Could not save the resumed agent's cleanup state: {error}"),
                );
                changed = true;
            }
        }
        let expired: Vec<_> = self.state.terminals.iter().filter_map(|(id, t)|
            matches!(t.sleep_phase, Some(SleepPhase::Waking { deadline, verified, ready, .. })
                if Instant::now() >= deadline && !(verified && ready && t.state == AgentState::Idle && t.sleep_probe.is_none()))
                .then_some(id.clone())).collect();
        for id in expired {
            self.abort_agent_wake(&id, "The agent did not confirm the saved conversation in time. Your conversation and held input are retained.");
            changed = true;
        }
        for terminal in self.state.terminals.values_mut() {
            if matches!(
                terminal.sleep_phase,
                Some(SleepPhase::Waking {
                    verified: true,
                    ready: true,
                    ..
                })
            ) && terminal.state == AgentState::Idle
                && terminal.sleep_probe.is_none()
            {
                terminal.sleep_phase = None;
                terminal.sleep_probe = None;
                terminal.sleeping_agent = None;
                terminal.idle_clock = crate::agent_sleep::IdleClock::default();
                changed = true;
            }
        }
        self.has_agent_wakes = self.state.terminals.values().any(|t| {
            matches!(
                t.sleep_phase,
                Some(SleepPhase::Waking { .. } | SleepPhase::Checking { .. })
            )
        });
        if changed {
            self.schedule_session_save();
        }
        changed
    }
}

/// Sleep has been qualified with Claude Code on every platform. The other
/// resumable agents, Codex included, have only been qualified on Unix.
fn sleep_supported(agent: crate::detect::Agent) -> bool {
    agent == crate::detect::Agent::Claude || cfg!(unix)
}

fn uncertain_cleanup_message(saved: &SleepingAgent) -> String {
    format!("Kelpie could not verify all processes from the failed resume, so automatic retry is blocked. After checking and stopping leftover agent tools, resume the saved conversation manually in a new pane with: {}", saved.resume_argv.join(" "))
}

#[cfg(test)]
#[path = "agent_sleep_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "agent_sleep_smoke.rs"]
mod smoke_tests;
