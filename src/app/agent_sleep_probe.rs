//! A bounded native /status query verifies Codex resumes without sending held task text.
use super::App;
use crate::agent_sleep::{NativeResumeProbe, NativeResumeProbeStage, SleepPhase};
use crate::api::schema::supervisor::DraftState;
use crate::detect::{Agent, AgentState};
use crate::terminal::TerminalId;
use std::time::{Duration, Instant};

const PROBE_STAGE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, PartialEq, Eq)]
enum ProbeAction {
    Wait,
    TypeStatus,
    TypeKeymap,
    FilterKeymap,
    DismissKeymap,
    ClearDisplay,
    SubmitCommand,
    ShowSessionTab,
    DismissStatus,
    Verified([u8; 36]),
    Failed(&'static str),
}

struct ProbeObservation<'a> {
    generation: u64,
    ready: bool,
    idle: bool,
    clean: bool,
    fresh_output: bool,
    content_seq: u64,
    owner_input_ms: Option<u64>,
    dimensions: (u16, u16),
    synchronized: bool,
    composer: Option<&'a str>,
    screen: &'a str,
    status_tab: Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
enum CheckRecovery {
    Wait,
    ClearOwnDraft,
    DismissKeymap,
    DismissStatus,
    Finished,
}

fn recover_check(
    probe: Option<NativeResumeProbe>,
    observed: &ProbeObservation<'_>,
    input_unchanged: bool,
) -> CheckRecovery {
    if observed.synchronized {
        return CheckRecovery::Wait;
    }
    let fresh = probe.is_none_or(|probe| {
        let after = match probe.stage {
            NativeResumeProbeStage::Typing { echo_after_seq, .. }
            | NativeResumeProbeStage::TypingKeymap { echo_after_seq, .. } => echo_after_seq,
            NativeResumeProbeStage::AwaitingKeymap {
                output_after_seq, ..
            }
            | NativeResumeProbeStage::FilteringKeymap {
                output_after_seq, ..
            }
            | NativeResumeProbeStage::ClosingKeymap {
                output_after_seq, ..
            }
            | NativeResumeProbeStage::ClearingDisplay {
                output_after_seq, ..
            }
            | NativeResumeProbeStage::Awaiting {
                output_after_seq, ..
            }
            | NativeResumeProbeStage::StatusSessionTab {
                output_after_seq, ..
            }
            | NativeResumeProbeStage::Dismissing {
                output_after_seq, ..
            }
            | NativeResumeProbeStage::Clearing { output_after_seq } => output_after_seq,
        };
        probe.generation == observed.generation
            && observed.content_seq > after
            && observed.fresh_output
    });
    if fresh && observed.idle && observed.clean && observed.composer == Some("") {
        CheckRecovery::Finished
    } else if fresh
        && observed.idle
        && input_unchanged
        && probe.is_some_and(|p| {
            p.owner_input_ms == observed.owner_input_ms
                && matches!(
                    (p.stage, observed.composer),
                    (NativeResumeProbeStage::Typing { .. }, Some("/status"))
                        | (NativeResumeProbeStage::TypingKeymap { .. }, Some("/keymap"))
                )
        })
    {
        CheckRecovery::ClearOwnDraft
    } else if fresh
        && input_unchanged
        && observed.composer.is_none()
        && probe.is_some_and(|p| {
            p.owner_input_ms == observed.owner_input_ms
                && matches!(
                    p.stage,
                    NativeResumeProbeStage::AwaitingKeymap { .. }
                        | NativeResumeProbeStage::FilteringKeymap { .. }
                )
        })
        && native_keymap(observed.screen).is_some()
    {
        CheckRecovery::DismissKeymap
    } else if fresh
        && input_unchanged
        && observed.composer.is_none()
        && probe.is_some_and(|p| {
            p.owner_input_ms == observed.owner_input_ms
                && matches!(
                    p.stage,
                    NativeResumeProbeStage::Awaiting { .. }
                        | NativeResumeProbeStage::StatusSessionTab { .. }
                )
        })
        && native_status_modal(observed.screen).is_some()
    {
        CheckRecovery::DismissStatus
    } else {
        CheckRecovery::Wait
    }
}

/// Return only the complete current native picker region. Its footer is not
/// evidence that Esc is bound: cancellation uses the picker's fixed Ctrl-C path.
fn native_keymap(screen: &str) -> Option<Vec<&str>> {
    let lines: Vec<_> = screen
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let start = lines.iter().position(|line| *line == "Keymap")?;
    let region = &lines[start..];
    if region.get(1) != Some(&"All configurable shortcuts.")
        || region.iter().skip(1).any(|line| *line == "Keymap")
        || region.last().copied()
            != Some("left/right group · enter edit shortcut · * custom · - unbound · esc close")
    {
        return None;
    }
    Some(region.to_vec())
}

fn keymap_clear_binding_verified(screen: &str) -> bool {
    let Some(lines) = native_keymap(screen) else {
        return false;
    };
    if lines
        .iter()
        .filter(|line| **line == "clear_terminal")
        .count()
        != 1
    {
        return false;
    }
    let rows: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("Clear Terminal"))
        .collect();
    if rows.len() != 1 {
        return false;
    }
    let tokens: Vec<_> = rows[0].trim_start_matches('›').split_whitespace().collect();
    tokens == ["Global", "Clear", "Terminal", "ctrl-l"]
        || tokens == ["Global", "*", "Clear", "Terminal", "ctrl-l"]
}

fn has_inline_status_evidence(screen: &str) -> bool {
    screen.lines().any(|line| {
        let line = line.trim().trim_matches(['│', '┃', '║']).trim();
        line.trim_start_matches('›').trim() == "/status" || line.starts_with("Session:")
    })
}

struct NativeStatusHistory<'a> {
    completed_blocks: usize,
    latest_session: Option<&'a str>,
}

/// Count only complete command/Session pairs. A typed composer with no result is
/// excluded. The latest marker must itself have a valid result before verification.
fn native_status_history(transcript: &str) -> NativeStatusHistory<'_> {
    let mut completed_blocks = 0;
    let mut saw_marker = false;
    let mut session = None;
    let mut invalid = false;
    for line in transcript.lines() {
        let line = line.trim();
        // Native Codex 0.172 echoes local slash commands without a prompt glyph.
        let marker = line == "/status"
            || line
                .strip_prefix('›')
                .is_some_and(|s| s.trim() == "/status");
        if marker {
            completed_blocks += usize::from(saw_marker && session.is_some() && !invalid);
            saw_marker = true;
            session = None;
            invalid = false;
            continue;
        }
        if !saw_marker {
            continue;
        }
        let row = line.trim_matches(['│', '┃', '║']).trim();
        let Some(value) = row.strip_prefix("Session:").map(str::trim) else {
            continue;
        };
        if !native_session_id(value) || session.is_some() {
            invalid = true;
        }
        session = Some(value);
    }
    let latest_session = session.filter(|_| saw_marker && !invalid);
    completed_blocks += usize::from(latest_session.is_some());
    NativeStatusHistory {
        completed_blocks,
        latest_session,
    }
}

#[cfg(test)]
fn native_status_session(transcript: &str) -> Option<&str> {
    native_status_history(transcript).latest_session
}

fn native_session_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// Codex 0.174 opens /status on Overview. Its modal replaces the composer,
/// and Left wraps to Session. Read only this coherent current frame, never a
/// status-looking block in scrollback. A malformed or duplicate ID fails closed.
fn native_status_modal(screen: &str) -> Option<Option<String>> {
    let mut lines = screen
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    // A tall viewport can retain ordinary transcript above the bottom modal.
    // Require one complete modal region ending at the final nonblank row.
    if !lines
        .find(|line| line.starts_with(">_ Session status"))?
        .strip_prefix(">_ Session status")?
        .trim()
        .starts_with('v')
    {
        return None;
    }
    if !lines
        .next()?
        .split_whitespace()
        .eq(["Overview", "Configuration", "Session"])
    {
        return None;
    }
    let mut session = None;
    let mut footer = false;
    while let Some(line) = lines.next() {
        if footer || line.starts_with(">_ Session status") {
            return None;
        }
        if (line.starts_with("←/→ tabs") && line.ends_with("esc close"))
            || line
                .split_whitespace()
                .eq(["←→", "↑/↓/j/k", "c", "all", "u", "usage", "esc"])
        {
            footer = true;
        }
        if let Some(value) = line
            .trim_start_matches('›')
            .trim()
            .strip_prefix("Session:")
            .map(str::trim)
        {
            if session.is_some() {
                return None;
            }
            let mut value = value.to_owned();
            // Native Codex stacks the label and wraps its value in narrow panes.
            // Read only adjacent UUID fragments, bounded to one complete ID.
            while value.len() < 36 {
                let fragment = lines.next()?;
                if !fragment.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
                    return None;
                }
                value.push_str(fragment);
            }
            if !native_session_id(&value) {
                return None;
            }
            session = Some(value);
        }
    }
    footer.then_some(session)
}

fn advance_probe(
    probe: &mut Option<NativeResumeProbe>,
    observed: &ProbeObservation<'_>,
    expected_session: &str,
    now: Instant,
    enter_delay: Duration,
) -> ProbeAction {
    if observed.synchronized {
        return ProbeAction::Wait;
    }
    let Some(current) = probe.as_mut() else {
        if !(observed.ready
            && observed.idle
            && observed.clean
            && (observed.fresh_output || expected_session.is_empty())
            && observed.composer == Some(""))
        {
            return ProbeAction::Wait;
        }
        // Legacy full-screen Codex redraws a single status card in place. Clear
        // only its display, using a binding verified in this running frontend,
        // before treating another identical card as fresh identity evidence.
        let clear_first = has_inline_status_evidence(observed.screen);
        *probe = Some(NativeResumeProbe {
            generation: observed.generation,
            owner_input_ms: observed.owner_input_ms,
            baseline_status_blocks: native_status_history(observed.screen).completed_blocks,
            dimensions: observed.dimensions,
            observed_session: None,
            next_check_at: now + PROBE_POLL_INTERVAL,
            stage: if clear_first {
                NativeResumeProbeStage::TypingKeymap {
                    echo_after_seq: observed.content_seq,
                    enter_after: now + enter_delay,
                    deadline: now + PROBE_STAGE_TIMEOUT,
                }
            } else {
                NativeResumeProbeStage::Typing {
                    echo_after_seq: observed.content_seq,
                    enter_after: now + enter_delay,
                    deadline: now + PROBE_STAGE_TIMEOUT,
                }
            },
        });
        return if clear_first {
            ProbeAction::TypeKeymap
        } else {
            ProbeAction::TypeStatus
        };
    };
    if current.generation != observed.generation {
        *probe = None;
        return ProbeAction::Wait;
    }
    if current.owner_input_ms != observed.owner_input_ms {
        return ProbeAction::Failed(
            "Input changed while checking the resumed conversation. Reopen this pane to retry.",
        );
    }
    if current.dimensions != observed.dimensions {
        return ProbeAction::Failed("The terminal size changed while checking the resumed conversation. Reopen this pane to retry.");
    }
    if now < current.next_check_at {
        return ProbeAction::Wait;
    }
    current.next_check_at = now + PROBE_POLL_INTERVAL;
    match current.stage {
        NativeResumeProbeStage::Clearing { .. } => ProbeAction::Wait,
        NativeResumeProbeStage::TypingKeymap {
            echo_after_seq,
            enter_after,
            deadline,
        }
        | NativeResumeProbeStage::Typing {
            echo_after_seq,
            enter_after,
            deadline,
        } => {
            if now >= deadline {
                return ProbeAction::Failed("The agent did not display its native status command safely. Your conversation and held input are retained.");
            }
            let keymap = matches!(current.stage, NativeResumeProbeStage::TypingKeymap { .. });
            if now < enter_after
                || observed.content_seq <= echo_after_seq
                || !observed.fresh_output
                || !observed.idle
                || observed.composer != Some(if keymap { "/keymap" } else { "/status" })
            {
                return ProbeAction::Wait;
            }
            current.stage = if keymap {
                NativeResumeProbeStage::AwaitingKeymap {
                    output_after_seq: observed.content_seq,
                    deadline: now + PROBE_STAGE_TIMEOUT,
                }
            } else {
                NativeResumeProbeStage::Awaiting {
                    output_after_seq: observed.content_seq,
                    deadline: now + PROBE_STAGE_TIMEOUT,
                }
            };
            ProbeAction::SubmitCommand
        }
        NativeResumeProbeStage::AwaitingKeymap {
            output_after_seq,
            deadline,
        }
        | NativeResumeProbeStage::FilteringKeymap {
            output_after_seq,
            deadline,
        } => {
            if now >= deadline {
                return ProbeAction::Failed("The agent's display-clear shortcut could not be verified. Your conversation remains open.");
            }
            if observed.content_seq <= output_after_seq
                || !observed.fresh_output
                || observed.composer.is_some()
            {
                return ProbeAction::Wait;
            }
            if matches!(current.stage, NativeResumeProbeStage::AwaitingKeymap { .. }) {
                if !native_keymap(observed.screen)
                    .is_some_and(|lines| lines.contains(&"Type to search shortcuts"))
                {
                    return ProbeAction::Wait;
                }
                current.stage = NativeResumeProbeStage::FilteringKeymap {
                    output_after_seq: observed.content_seq,
                    deadline: now + PROBE_STAGE_TIMEOUT,
                };
                ProbeAction::FilterKeymap
            } else {
                if !keymap_clear_binding_verified(observed.screen) {
                    return ProbeAction::Wait;
                }
                current.stage = NativeResumeProbeStage::ClosingKeymap {
                    output_after_seq: observed.content_seq,
                    deadline: now + PROBE_STAGE_TIMEOUT,
                };
                ProbeAction::DismissKeymap
            }
        }
        NativeResumeProbeStage::ClosingKeymap {
            output_after_seq,
            deadline,
        }
        | NativeResumeProbeStage::ClearingDisplay {
            output_after_seq,
            deadline,
        } => {
            if now >= deadline {
                return ProbeAction::Failed("The agent did not return to a fresh empty display. Your conversation remains open.");
            }
            if observed.content_seq <= output_after_seq
                || !observed.fresh_output
                || !observed.idle
                || !observed.clean
                || observed.composer != Some("")
            {
                return ProbeAction::Wait;
            }
            if matches!(current.stage, NativeResumeProbeStage::ClosingKeymap { .. }) {
                current.stage = NativeResumeProbeStage::ClearingDisplay {
                    output_after_seq: observed.content_seq,
                    deadline: now + PROBE_STAGE_TIMEOUT,
                };
                ProbeAction::ClearDisplay
            } else {
                if has_inline_status_evidence(observed.screen) {
                    return ProbeAction::Wait;
                }
                current.baseline_status_blocks = 0;
                current.stage = NativeResumeProbeStage::Typing {
                    echo_after_seq: observed.content_seq,
                    enter_after: now + enter_delay,
                    deadline: now + PROBE_STAGE_TIMEOUT,
                };
                ProbeAction::TypeStatus
            }
        }
        NativeResumeProbeStage::Awaiting {
            output_after_seq,
            deadline,
        } => {
            if now >= deadline {
                return ProbeAction::Failed("The agent did not confirm its conversation in the native status response. Your conversation and held input are retained.");
            }
            if observed.content_seq <= output_after_seq || !observed.fresh_output {
                return ProbeAction::Wait;
            }
            if observed.composer.is_none()
                && observed.status_tab == Some(0)
                && native_status_modal(observed.screen) == Some(None)
            {
                // Admission required an empty composer; this fresh modal was
                // opened by our own command, so its initial tab is Overview.
                current.stage = NativeResumeProbeStage::StatusSessionTab {
                    output_after_seq: observed.content_seq,
                    deadline: now + PROBE_STAGE_TIMEOUT,
                };
                return ProbeAction::ShowSessionTab;
            }
            let history = native_status_history(observed.screen);
            if history.completed_blocks <= current.baseline_status_blocks {
                return ProbeAction::Wait;
            }
            let Some(session) = history.latest_session else {
                return ProbeAction::Wait;
            };
            if !expected_session.is_empty() && session != expected_session {
                return ProbeAction::Failed("The agent opened a different conversation. Your saved conversation is retained; no task input was sent.");
            }
            let Ok(session_bytes) = session.as_bytes().try_into() else {
                return ProbeAction::Failed("The native conversation identity is invalid.");
            };
            current.observed_session = Some(session_bytes);
            if observed.idle && observed.clean && observed.composer == Some("") {
                *probe = None;
                return ProbeAction::Verified(session_bytes);
            }
            current.stage = NativeResumeProbeStage::Dismissing {
                output_after_seq: observed.content_seq,
                deadline: now + PROBE_STAGE_TIMEOUT,
            };
            ProbeAction::DismissStatus
        }
        NativeResumeProbeStage::StatusSessionTab {
            output_after_seq,
            deadline,
        } => {
            if now >= deadline {
                return ProbeAction::Failed("The native status tab did not confirm the conversation. Your conversation and held input are retained.");
            }
            if observed.content_seq <= output_after_seq
                || !observed.fresh_output
                || observed.composer.is_some()
                || observed.status_tab != Some(2)
            {
                return ProbeAction::Wait;
            }
            let Some(Some(session)) = native_status_modal(observed.screen) else {
                return ProbeAction::Wait;
            };
            if !expected_session.is_empty() && session != expected_session {
                return ProbeAction::Failed("The agent opened a different conversation. Your saved conversation is retained; no task input was sent.");
            }
            let Ok(session) = session.as_bytes().try_into() else {
                return ProbeAction::Failed("The native conversation identity is invalid.");
            };
            current.observed_session = Some(session);
            current.stage = NativeResumeProbeStage::Dismissing {
                output_after_seq: observed.content_seq,
                deadline: now + PROBE_STAGE_TIMEOUT,
            };
            ProbeAction::DismissStatus
        }
        NativeResumeProbeStage::Dismissing {
            output_after_seq,
            deadline,
        } => {
            if now >= deadline {
                return ProbeAction::Failed("The agent's status view did not return to an empty composer. Your conversation and held input are retained.");
            }
            if observed.content_seq > output_after_seq
                && observed.fresh_output
                && observed.idle
                && observed.clean
                && observed.composer == Some("")
            {
                let Some(session) = current.observed_session else {
                    return ProbeAction::Failed("The native conversation identity is missing.");
                };
                *probe = None;
                ProbeAction::Verified(session)
            } else {
                ProbeAction::Wait
            }
        }
    }
}

impl App {
    pub(crate) fn advance_native_resume_probes(&mut self) -> (bool, Vec<(TerminalId, String)>) {
        let now = Instant::now();
        let candidates: Vec<_> = self
            .state
            .terminals
            .iter()
            .filter_map(|(id, terminal)| {
                let candidate = match terminal.sleep_phase? {
                    SleepPhase::Checking { next_check_at, .. } => now >= next_check_at,
                    SleepPhase::Waking {
                        verified, ready, ..
                    } => {
                        terminal
                            .sleeping_agent
                            .as_ref()
                            .is_some_and(|s| s.agent == "codex")
                            && (terminal.sleep_probe.is_some() || (!verified && ready))
                    }
                    SleepPhase::Asleep => false,
                };
                (candidate
                    && (matches!(terminal.sleep_phase, Some(SleepPhase::Checking { .. }))
                        || terminal.effective_known_agent() == Some(Agent::Codex))
                    && terminal.sleep_probe.is_none_or(|p| now >= p.next_check_at))
                .then_some(id.clone())
            })
            .collect();
        let Some(profile) = crate::supervisor::profile::profile_for(Agent::Codex) else {
            return (false, Vec::new());
        };
        let mut errors = Vec::new();
        let mut changed = false;
        for id in candidates {
            if let Some(terminal) = self.state.terminals.get_mut(&id) {
                if let Some(SleepPhase::Checking {
                    generation,
                    root,
                    frontend,
                    next_check_at,
                    deadline,
                    cancelled,
                    ..
                }) = terminal.sleep_phase.as_mut()
                {
                    *next_check_at = now + PROBE_POLL_INTERVAL;
                    let intact = self.terminal_runtimes.get(&id).is_some_and(|runtime| {
                        runtime.child_pid() == Some(root.0)
                            && crate::platform::process_start_token(root.0) == Some(root.1)
                            && crate::platform::process_start_token(frontend.0) == Some(frontend.1)
                    }) && *generation == terminal.sleep_generation;
                    if !intact {
                        terminal.sleep_phase = None;
                        terminal.sleep_probe = None;
                        terminal.idle_clock = crate::agent_sleep::IdleClock::default();
                        terminal.restore_error = None;
                        changed = true;
                        // Held input has its own root/frontend fence and cannot
                        // be delivered to a replacement runtime or returned shell.
                        continue;
                    }
                    if now >= *deadline && terminal.restore_error.is_none() {
                        *cancelled = true;
                        terminal.idle_clock = crate::agent_sleep::IdleClock::default();
                        terminal.restore_error = Some("Conversation check timed out. Press Esc to return to the agent; input is held.".into());
                        changed = true;
                    }
                }
            }
            let Some(runtime) = self.terminal_runtimes.get(&id) else {
                continue;
            };
            let sync_before = runtime.synchronized_output_state();
            if sync_before.0 {
                continue;
            }
            let Some(dimensions) = runtime.terminal_dimensions() else {
                continue;
            };
            let content_seq = runtime.content_seq();
            if !content_seq.is_multiple_of(2) {
                continue;
            }
            let Some(text) = runtime.active_area_text() else {
                continue;
            };
            let ansi = runtime.screen_bottom_styled_ansi(usize::from(dimensions.1));
            let status_tab = ansi.as_deref().and_then(|ansi| {
                crate::supervisor::draft::emphasized_tab(
                    ansi,
                    &["Overview", "Configuration", "Session"],
                )
            });
            if runtime.content_seq() != content_seq
                || runtime.synchronized_output_state() != sync_before
                || runtime.terminal_dimensions() != Some(dimensions)
            {
                continue;
            }
            let activity = runtime.supervisor_activity();
            let owner_input = activity.last_owner_input_ms();
            let output = activity.last_output_ms();
            let draft = crate::supervisor::draft::derive_draft(
                ansi.as_deref(),
                Some(profile),
                false,
                owner_input,
                output,
            );
            let composer = ansi
                .as_deref()
                .and_then(|ansi| crate::supervisor::draft::draft_box_text(ansi, profile));
            let detected = crate::detect::detect_agent_with_osc(
                Some(Agent::Codex),
                &text,
                &runtime.agent_osc_title(),
                &runtime.agent_osc_progress(),
            );
            let Some(terminal) = self.state.terminals.get_mut(&id) else {
                continue;
            };
            let (generation, ready, started_at_ms, expected_session) = match terminal.sleep_phase {
                Some(SleepPhase::Waking {
                    generation,
                    ready,
                    started_at_ms,
                    ..
                }) => {
                    let Some(saved) = terminal.sleeping_agent.as_ref() else {
                        continue;
                    };
                    (
                        generation,
                        ready,
                        started_at_ms,
                        saved.session_ref.value.clone(),
                    )
                }
                Some(SleepPhase::Checking {
                    generation,
                    input_at_start,
                    started_at_ms,
                    session,
                    cancelled,
                    ..
                }) => {
                    if activity.last_input_ms_for_sleep() != input_at_start && !cancelled {
                        errors.push((id, "Input changed during the conversation check.".into()));
                        continue;
                    }
                    if cancelled {
                        let idle = terminal.state == AgentState::Idle
                            && detected.state == AgentState::Idle
                            && !detected.skip_state_update
                            && !detected.visible_blocker
                            && !detected.visible_working;
                        let recovery = recover_check(
                            terminal.sleep_probe,
                            &ProbeObservation {
                                generation,
                                ready: true,
                                idle,
                                clean: draft == DraftState::Clean,
                                fresh_output: output.is_some_and(|stamp| stamp >= started_at_ms),
                                content_seq,
                                owner_input_ms: owner_input,
                                dimensions,
                                synchronized: false,
                                composer: composer.as_deref(),
                                screen: &text,
                                status_tab,
                            },
                            activity.last_input_ms_for_sleep() == input_at_start,
                        );
                        if recovery == CheckRecovery::Finished {
                            terminal.sleep_phase = None;
                            terminal.sleep_probe = None;
                            terminal.restore_error = None;
                            changed = true;
                        } else if matches!(
                            recovery,
                            CheckRecovery::ClearOwnDraft
                                | CheckRecovery::DismissKeymap
                                | CheckRecovery::DismissStatus
                        ) && runtime.content_seq() == content_seq
                            && runtime.synchronized_output_state() == sync_before
                            && runtime.terminal_dimensions() == Some(dimensions)
                            && activity.last_owner_input_ms() == owner_input
                        {
                            let input: &'static [u8] = match recovery {
                                CheckRecovery::ClearOwnDraft => b"\x15",
                                CheckRecovery::DismissKeymap => b"\x03",
                                CheckRecovery::DismissStatus => b"\x1b",
                                _ => unreachable!(),
                            };
                            activity.trip_submit_fences();
                            if runtime
                                .try_send_bytes(bytes::Bytes::from_static(input))
                                .is_ok()
                            {
                                // Only our exact draft or positively identified
                                // owned modal. Require a fresh empty composer next.
                                activity.record_automatic_input();
                                if let Some(probe) = terminal.sleep_probe.as_mut() {
                                    probe.stage = NativeResumeProbeStage::Clearing {
                                        output_after_seq: content_seq,
                                    };
                                }
                                if let Some(SleepPhase::Checking { input_at_start, .. }) =
                                    terminal.sleep_phase.as_mut()
                                {
                                    *input_at_start = activity.last_input_ms_for_sleep();
                                }
                            }
                        }
                        continue;
                    }
                    if session.is_some() {
                        continue;
                    }
                    (generation, true, started_at_ms, String::new())
                }
                _ => continue,
            };
            let observed = ProbeObservation {
                generation,
                ready,
                idle: terminal.state == AgentState::Idle
                    && detected.state == AgentState::Idle
                    && !detected.skip_state_update
                    && !detected.visible_blocker
                    && !detected.visible_working,
                clean: draft == DraftState::Clean,
                fresh_output: output.is_some_and(|output| output >= started_at_ms),
                content_seq,
                owner_input_ms: owner_input,
                dimensions,
                synchronized: false,
                composer: composer.as_deref(),
                screen: &text,
                status_tab,
            };
            let action = advance_probe(
                &mut terminal.sleep_probe,
                &observed,
                &expected_session,
                now,
                Duration::from_millis(profile.submit_enter_delay_ms),
            );
            if !matches!(action, ProbeAction::Wait | ProbeAction::Failed(_))
                && (runtime.content_seq() != content_seq
                    || activity.last_owner_input_ms() != owner_input
                    || runtime.synchronized_output_state() != sync_before
                    || runtime.terminal_dimensions() != Some(dimensions))
            {
                errors.push((id, "The agent changed while preparing its native status check. Reopen this pane to retry safely.".into()));
                continue;
            }
            let input = match action {
                ProbeAction::TypeStatus => Some(&b"/status"[..]),
                ProbeAction::TypeKeymap => Some(&b"/keymap"[..]),
                ProbeAction::FilterKeymap => Some(&b"clear_terminal"[..]),
                ProbeAction::DismissKeymap => Some(&b"\x03"[..]),
                ProbeAction::ClearDisplay => Some(&b"\x0c"[..]),
                ProbeAction::SubmitCommand => Some(&b"\r"[..]),
                ProbeAction::ShowSessionTab => Some(&b"\x1b[D"[..]),
                ProbeAction::DismissStatus => Some(&b"\x1b"[..]),
                ProbeAction::Verified(session) => {
                    // Native status comes from this frontend. Shared-daemon hooks
                    // may carry a different frontend's inherited pane environment.
                    if let Some(session_ref) = std::str::from_utf8(&session)
                        .ok()
                        .and_then(crate::agent_resume::AgentSessionRef::id)
                    {
                        if let Some(authority) = terminal
                            .hook_authority
                            .as_mut()
                            .filter(|a| a.agent_label == "codex")
                        {
                            authority.session_ref = Some(session_ref.clone());
                        }
                        terminal.set_persisted_agent_session(
                            crate::agent_resume::PersistedAgentSession {
                                source: "kelpie:codex".into(),
                                agent: "codex".into(),
                                session_ref,
                            },
                        );
                    }
                    match terminal.sleep_phase.as_mut() {
                        Some(SleepPhase::Waking {
                            verified, ready, ..
                        }) => {
                            *verified = true;
                            *ready = true;
                        }
                        Some(SleepPhase::Checking {
                            session: saved,
                            cancelled,
                            ..
                        }) => {
                            *saved = Some(session);
                            if !*cancelled {
                                terminal.idle_clock.acknowledge_identity_check(
                                    activity
                                        .last_input_ms_for_sleep()
                                        .max(terminal.last_state_change_ms),
                                );
                                self.next_agent_sleep_check = now;
                            }
                        }
                        _ => {}
                    }
                    None
                }
                ProbeAction::Failed(message) => {
                    errors.push((id.clone(), message.to_owned()));
                    None
                }
                ProbeAction::Wait => None,
            };
            if let Some(input) = input {
                if let Some(SleepPhase::Waking { ready, .. }) = terminal.sleep_phase.as_mut() {
                    *ready = false;
                }
                activity.trip_submit_fences();
                if runtime
                    .try_send_bytes(bytes::Bytes::from_static(input))
                    .is_err()
                {
                    errors.push((id, "Could not send the native conversation check. Your conversation and held input are retained.".into()));
                } else {
                    activity.record_automatic_input();
                    if let Some(SleepPhase::Checking { input_at_start, .. }) =
                        terminal.sleep_phase.as_mut()
                    {
                        *input_at_start = activity.last_input_ms_for_sleep();
                    }
                }
            }
        }
        (changed, errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAVED: &str = "01a23d2c-6740-74d0-9035-0132d60d6c43";
    const OTHER: &str = "01a23d2c-6740-74d0-9035-0132d60d6c44";
    const DELAY: Duration = Duration::from_millis(300);

    const KEYMAP: &str = "Keymap\nAll configurable shortcuts.\nType to search shortcuts\nGlobal  Clear Terminal  ctrl-l\nleft/right group · enter edit shortcut · * custom · - unbound · esc close";

    #[test]
    fn repeated_status_requires_verified_binding_and_observed_display_clear() {
        let now = Instant::now();
        let old = format!("/status\nSession: {SAVED}");
        let filtered = KEYMAP.replace("Type to search shortcuts", "clear_terminal");
        let mut probe = None;
        let mut observed = observation(&old);
        let step =
            |probe: &mut Option<NativeResumeProbe>, observed: &ProbeObservation<'_>, tick| {
                advance_probe(
                    probe,
                    observed,
                    SAVED,
                    now + Duration::from_millis(tick),
                    DELAY,
                )
            };
        assert_eq!(step(&mut probe, &observed, 0), ProbeAction::TypeKeymap);
        observed.content_seq = 4;
        observed.composer = Some("/keymap");
        observed.clean = false;
        assert_eq!(step(&mut probe, &observed, 300), ProbeAction::SubmitCommand);
        observed.content_seq = 6;
        observed.screen = KEYMAP;
        observed.composer = None;
        observed.idle = false;
        assert_eq!(step(&mut probe, &observed, 500), ProbeAction::FilterKeymap);
        observed.screen = &filtered;
        assert_eq!(step(&mut probe, &observed, 600), ProbeAction::Wait);
        observed.content_seq = 8;
        assert_eq!(step(&mut probe, &observed, 700), ProbeAction::DismissKeymap);
        observed.content_seq = 10;
        observed.screen = &old;
        observed.composer = Some("");
        observed.idle = true;
        observed.clean = true;
        assert_eq!(step(&mut probe, &observed, 900), ProbeAction::ClearDisplay);
        observed.content_seq = 12;
        assert_eq!(step(&mut probe, &observed, 1100), ProbeAction::Wait);
        observed.screen = "› Ask Codex to do anything";
        observed.content_seq = 14;
        assert_eq!(step(&mut probe, &observed, 1300), ProbeAction::TypeStatus);
        observed.composer = Some("/status");
        observed.clean = false;
        observed.content_seq = 16;
        assert_eq!(
            step(&mut probe, &observed, 1600),
            ProbeAction::SubmitCommand
        );
        observed.screen = &old;
        observed.composer = Some("");
        observed.clean = true;
        assert_eq!(step(&mut probe, &observed, 1800), ProbeAction::Wait);
        observed.content_seq = 18;
        assert_eq!(
            step(&mut probe, &observed, 2000),
            ProbeAction::Verified(SAVED.as_bytes().try_into().unwrap())
        );
    }

    #[test]
    fn display_clear_rejects_unknown_or_ambiguous_shortcuts_and_partial_old_cards() {
        let filtered = KEYMAP.replace("Type to search shortcuts", "clear_terminal");
        assert!(keymap_clear_binding_verified(&filtered));
        assert!(keymap_clear_binding_verified(
            &filtered.replace("Global  Clear", "Global  *  Clear")
        ));
        for text in [
            KEYMAP.to_string(),
            filtered.replace("ctrl-l", "ctrl-k"),
            filtered.replace("ctrl-l", "ctrl-l, alt-l"),
            filtered.replace("ctrl-l", "-"),
            filtered.replace(
                "Global  Clear Terminal  ctrl-l",
                "Global  Clear Terminal  ctrl-l\nGlobal  Clear Terminal  ctrl-l",
            ),
            filtered.replace("esc close", "esc cl…"),
        ] {
            assert!(!keymap_clear_binding_verified(&text));
        }
        assert!(has_inline_status_evidence(&format!("Session: {SAVED}")));
        assert!(has_inline_status_evidence("› /status"));
    }

    #[test]
    fn cancelled_keymap_check_only_closes_owned_ui_and_never_clears_display() {
        let now = Instant::now();
        let old = format!("/status\nSession: {SAVED}");
        let mut probe = None;
        let mut observed = observation(&old);
        assert_eq!(
            advance_probe(&mut probe, &observed, "", now, DELAY),
            ProbeAction::TypeKeymap
        );
        observed.composer = Some("/keymap");
        observed.clean = false;
        observed.content_seq = 4;
        assert_eq!(
            recover_check(probe, &observed, true),
            CheckRecovery::ClearOwnDraft
        );
        assert_eq!(recover_check(probe, &observed, false), CheckRecovery::Wait);
        assert_eq!(
            advance_probe(&mut probe, &observed, "", now + DELAY, DELAY),
            ProbeAction::SubmitCommand
        );
        observed.screen = KEYMAP;
        observed.composer = None;
        observed.idle = false;
        observed.content_seq = 6;
        assert_eq!(
            recover_check(probe, &observed, true),
            CheckRecovery::DismissKeymap
        );
        assert_eq!(recover_check(probe, &observed, false), CheckRecovery::Wait);
        observed.screen = "unrelated modal";
        assert_eq!(recover_check(probe, &observed, true), CheckRecovery::Wait);
        probe.as_mut().unwrap().stage = NativeResumeProbeStage::ClosingKeymap {
            output_after_seq: 6,
            deadline: now + PROBE_STAGE_TIMEOUT,
        };
        observed.screen = &old;
        observed.composer = Some("");
        observed.clean = true;
        observed.idle = true;
        assert_eq!(recover_check(probe, &observed, true), CheckRecovery::Wait);
        observed.content_seq = 8;
        assert_eq!(
            recover_check(probe, &observed, true),
            CheckRecovery::Finished
        );
    }

    fn observation(screen: &str) -> ProbeObservation<'_> {
        ProbeObservation {
            generation: 4,
            ready: true,
            idle: true,
            clean: true,
            fresh_output: true,
            content_seq: 2,
            owner_input_ms: None,
            dimensions: (120, 36),
            synchronized: false,
            composer: Some(""),
            screen,
            status_tab: None,
        }
    }

    fn submitted(now: Instant) -> Option<NativeResumeProbe> {
        let mut probe = None;
        let mut observed = observation("");
        assert_eq!(
            advance_probe(&mut probe, &observed, SAVED, now, DELAY),
            ProbeAction::TypeStatus
        );
        observed.content_seq = 4;
        observed.clean = false;
        observed.composer = Some("/status");
        assert_eq!(
            advance_probe(&mut probe, &observed, SAVED, now + DELAY, DELAY),
            ProbeAction::SubmitCommand
        );
        probe
    }

    #[test]
    fn cancelled_sleep_clears_only_its_exact_unsubmitted_status_draft() {
        let now = Instant::now();
        let mut probe = None;
        let mut observed = observation("");
        assert_eq!(
            advance_probe(&mut probe, &observed, "", now, DELAY),
            ProbeAction::TypeStatus
        );
        observed.content_seq = 4;
        observed.clean = false;
        observed.composer = Some("/status");
        assert_eq!(
            recover_check(probe, &observed, true),
            CheckRecovery::ClearOwnDraft
        );
        assert_eq!(recover_check(probe, &observed, false), CheckRecovery::Wait);
        observed.composer = Some("/status my text");
        assert_eq!(recover_check(probe, &observed, true), CheckRecovery::Wait);
        observed.composer = Some("/status");
        let mut clearing = probe.unwrap();
        clearing.stage = NativeResumeProbeStage::Clearing {
            output_after_seq: 4,
        };
        observed.clean = true;
        observed.composer = Some("");
        assert_eq!(
            recover_check(Some(clearing), &observed, true),
            CheckRecovery::Wait
        );
        observed.content_seq = 6;
        assert_eq!(
            recover_check(Some(clearing), &observed, true),
            CheckRecovery::Finished
        );
        observed.idle = false;
        assert_eq!(
            recover_check(Some(clearing), &observed, true),
            CheckRecovery::Wait
        );
    }

    #[test]
    fn sleep_identity_capture_starts_without_hook_id_or_new_idle_output() {
        let now = Instant::now();
        let mut probe = None;
        let mut observed = observation("");
        observed.fresh_output = false;
        assert_eq!(
            advance_probe(&mut probe, &observed, "", now, DELAY),
            ProbeAction::TypeStatus
        );
        observed.composer = Some("/status");
        observed.clean = false;
        observed.content_seq = 4;
        assert_eq!(
            advance_probe(&mut probe, &observed, "", now + DELAY, DELAY),
            ProbeAction::Wait
        );
        observed.fresh_output = true;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                "",
                now + DELAY + Duration::from_millis(100),
                DELAY
            ),
            ProbeAction::SubmitCommand
        );
        let fresh = format!("/status\nSession: {OTHER}\n");
        observed.screen = &fresh;
        observed.content_seq = 6;
        observed.composer = Some("");
        observed.clean = true;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                "",
                now + Duration::from_millis(600),
                DELAY
            ),
            ProbeAction::Verified(OTHER.as_bytes().try_into().unwrap())
        );
    }

    #[test]
    fn native_modal_accepts_complete_compact_footer_without_weakening_identity() {
        let overview = ">_ Session status v0.174.0\nOverview Configuration Session\nModel: test\n←→  ↑/↓/j/k  c all  u usage  esc";
        assert_eq!(native_status_modal(overview), Some(None));
        let session = overview.replace("Model: test", &format!("Session: {SAVED}"));
        assert_eq!(native_status_modal(&session), Some(Some(SAVED.to_owned())));
        let wrapped = session.replace(
            &format!("Session: {SAVED}"),
            &format!("Session:\n{}\n{}", &SAVED[..29], &SAVED[29..]),
        );
        assert_eq!(native_status_modal(&wrapped), Some(Some(SAVED.to_owned())));
        assert_eq!(
            native_status_modal(&wrapped.replace(&SAVED[29..], "not a UUID continuation")),
            None
        );
        assert_eq!(
            native_status_modal(&session.replace("u usage  esc", "u usage")),
            None
        );
        assert_eq!(
            native_status_modal(&format!("{session}\nSession: {OTHER}")),
            None
        );
        assert_eq!(
            native_status_modal(&session.replace(SAVED, "truncated-uuid")),
            None
        );
    }

    #[test]
    fn native_modal_identity_requires_fresh_selected_tabs_then_fresh_closed_composer() {
        let now = Instant::now();
        let mut probe = submitted(now);
        let overview = ">_ Session status v0.174.0\nOverview Configuration Session\nModel: test\n←/→ tabs · ↑/↓ select · esc close";
        let session = format!(">_ Session status v0.174.0\nOverview Configuration Session\nSession: {SAVED}\n←/→ tabs · ↑/↓ select · esc close");
        let old = format!("/status\nSession: {OTHER}\n");
        let mut observed = observation(&old);
        observed.screen = overview;
        observed.composer = None;
        observed.clean = false;
        observed.status_tab = Some(0);
        observed.content_seq = 4;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.content_seq = 6;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(500),
                DELAY
            ),
            ProbeAction::ShowSessionTab
        );
        observed.screen = &session;
        observed.status_tab = Some(2);
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(600),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.content_seq = 8;
        observed.status_tab = Some(1);
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(700),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.status_tab = Some(2);
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(800),
                DELAY
            ),
            ProbeAction::DismissStatus
        );
        observed.composer = Some("");
        observed.clean = true;
        observed.screen = "";
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(900),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.content_seq = 10;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(1000),
                DELAY
            ),
            ProbeAction::Verified(SAVED.as_bytes().try_into().unwrap())
        );
    }

    #[test]
    fn native_modal_identity_rejects_missing_controls_duplicate_ids_and_wrong_conversation() {
        let now = Instant::now();
        let screen = format!(">_ Session status v0.174.0\nOverview Configuration Session\nSession: {OTHER}\n←/→ tabs · esc close");
        assert_eq!(native_status_modal(&screen), Some(Some(OTHER.to_owned())));
        assert_eq!(
            native_status_modal(&screen.replace("←/→ tabs · esc close", "")),
            None
        );
        assert_eq!(
            native_status_modal(&format!("{screen}\nSession: {SAVED}")),
            None
        );
        assert_eq!(
            native_status_modal(&format!("previous transcript\n{screen}")),
            Some(Some(OTHER.to_owned()))
        );
        assert_eq!(native_status_modal(&format!("{screen}\n{screen}")), None);
        let mut probe = submitted(now);
        probe.as_mut().unwrap().stage = NativeResumeProbeStage::StatusSessionTab {
            output_after_seq: 4,
            deadline: now + PROBE_STAGE_TIMEOUT,
        };
        let mut observed = observation("");
        observed.screen = &screen;
        observed.composer = None;
        observed.status_tab = Some(2);
        observed.content_seq = 6;
        assert!(matches!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(500),
                DELAY
            ),
            ProbeAction::Failed(_)
        ));
        assert!(probe.is_some());
    }

    #[test]
    fn native_status_identity_requires_latest_exact_command_and_strict_session_row() {
        let stale = format!("› /status\nSession: {SAVED}\n› /status\n");
        assert_eq!(native_status_session(&stale), None);
        assert_eq!(native_status_session(&format!("Session: {SAVED}\n")), None);
        assert_eq!(
            native_status_session(&format!("› explain /status\nSession: {SAVED}\n")),
            None
        );
        assert_eq!(
            native_status_session(&format!("› /status\nSession: {SAVED} extra\n")),
            None
        );
        assert_eq!(
            native_status_session(&format!("› /status\nSession: {SAVED}\nSession: {OTHER}\n")),
            None
        );
        let fresh = format!("› /status\nSession: {OTHER}\n› /status\n│ Session:    {SAVED} │\n");
        assert_eq!(native_status_session(&fresh), Some(SAVED));
        assert_eq!(
            native_status_session(&format!("/status\n  Session:    {SAVED}\n")),
            Some(SAVED)
        );
        assert_eq!(
            native_status_session(&format!("/status\nSession: {SAVED}\n/status\n")),
            None
        );
    }

    #[test]
    fn status_probe_never_types_without_fresh_ready_empty_idle_composer() {
        let now = Instant::now();
        for missing in 0..6 {
            let mut observed = observation("");
            match missing {
                0 => observed.ready = false,
                1 => observed.idle = false,
                2 => observed.clean = false,
                3 => observed.fresh_output = false,
                4 => observed.composer = None,
                _ => observed.composer = Some("unsent user draft"),
            }
            let mut probe = None;
            assert_eq!(
                advance_probe(&mut probe, &observed, SAVED, now, DELAY),
                ProbeAction::Wait
            );
            assert!(probe.is_none());
        }
    }

    #[test]
    fn status_enter_waits_for_profile_delay_and_exact_fresh_command_echo() {
        let now = Instant::now();
        let mut probe = None;
        let mut observed = observation("");
        assert_eq!(
            advance_probe(&mut probe, &observed, SAVED, now, DELAY),
            ProbeAction::TypeStatus
        );
        observed.content_seq = 4;
        observed.composer = Some("/status");
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(100),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.content_seq = 2;
        assert_eq!(
            advance_probe(&mut probe, &observed, SAVED, now + DELAY, DELAY),
            ProbeAction::Wait
        );
        observed.content_seq = 4;
        observed.composer = Some("/status unexpected draft");
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.composer = Some("/status");
        observed.idle = false;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(500),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.idle = true;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(600),
                DELAY
            ),
            ProbeAction::SubmitCommand
        );
    }

    #[test]
    fn stale_status_cannot_verify_but_fresh_inline_status_can() {
        let now = Instant::now();
        let mut probe = submitted(now);
        let screen = format!("› /status\nSession: {SAVED}\n");
        let mut observed = observation(&screen);
        observed.content_seq = 4;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::Wait
        );
        assert!(probe.is_some());
        observed.content_seq = 6;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(500),
                DELAY
            ),
            ProbeAction::Verified(SAVED.as_bytes().try_into().unwrap())
        );
        assert!(probe.is_none());
    }

    fn submitted_with_existing_status(now: Instant, existing: &str) -> Option<NativeResumeProbe> {
        // Exercise the count defense independently of the display-clear preflight.
        let mut probe = submitted(now);
        probe.as_mut().unwrap().baseline_status_blocks =
            native_status_history(existing).completed_blocks;
        probe
    }

    #[test]
    fn old_status_card_redraw_cannot_verify_but_a_new_identical_card_can() {
        let now = Instant::now();
        let old_card = format!("/status\nSession: {SAVED}\n");
        let mut probe = submitted_with_existing_status(now, &old_card);
        // Enter clears the current composer and causes fresh PTY output before
        // the new local command result appears. Only the old complete card remains.
        let cleared = format!("{old_card}\n› Ask Codex to do anything\n");
        let mut observed = observation(&cleared);
        observed.content_seq = 6;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::Wait
        );
        assert!(probe.is_some());
        let new_card = format!("{old_card}\n/status\nSession: {SAVED}\n");
        observed.screen = &new_card;
        observed.content_seq = 8;
        assert_eq!(native_status_history(&new_card).completed_blocks, 2);
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(500),
                DELAY
            ),
            ProbeAction::Verified(SAVED.as_bytes().try_into().unwrap())
        );
        assert!(probe.is_none());
    }

    #[test]
    fn increased_status_count_checks_latest_identity_and_rollover_stays_held() {
        let now = Instant::now();
        let old_card = format!("/status\nSession: {SAVED}\n");
        let mut probe = submitted_with_existing_status(now, &old_card);
        let rolled = format!("/status\nSession: {OTHER}\n");
        let mut observed = observation(&rolled);
        observed.content_seq = 6;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::Wait
        );
        assert!(
            probe.is_some(),
            "a full transcript window cannot prove a new block when its count is unchanged"
        );
        let new_wrong_card = format!("{old_card}\n/status\nSession: {OTHER}\n");
        observed.screen = &new_wrong_card;
        observed.content_seq = 8;
        assert!(matches!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(500),
                DELAY
            ),
            ProbeAction::Failed(_)
        ));
    }

    #[test]
    fn geometry_changes_and_synchronized_frames_cannot_authorize_status() {
        let now = Instant::now();
        let mut probe = None;
        let mut observed = observation("");
        observed.synchronized = true;
        assert_eq!(
            advance_probe(&mut probe, &observed, SAVED, now, DELAY),
            ProbeAction::Wait
        );
        assert!(probe.is_none());
        let mut probe = submitted(now);
        let screen = format!("/status\nSession: {SAVED}\n");
        observed.screen = &screen;
        observed.content_seq = 6;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::Wait
        );
        assert!(probe.is_some());
        observed.synchronized = false;
        observed.dimensions.0 += 1;
        assert!(matches!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(500),
                DELAY
            ),
            ProbeAction::Failed(_)
        ));
        assert!(probe.is_some());
    }

    #[test]
    fn fresh_different_session_fails_without_releasing_input() {
        let now = Instant::now();
        let mut probe = submitted(now);
        let screen = format!("› /status\nSession: {OTHER}\n");
        let mut observed = observation(&screen);
        observed.content_seq = 6;
        assert!(matches!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::Failed(_)
        ));
        assert!(probe.is_some());
    }

    #[test]
    fn modal_status_requires_new_output_and_empty_idle_composer_after_escape() {
        let now = Instant::now();
        let mut probe = submitted(now);
        let screen = format!("› /status\nSession: {SAVED}\n");
        let mut observed = observation(&screen);
        observed.content_seq = 6;
        observed.clean = false;
        observed.composer = None;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::DismissStatus
        );
        observed.clean = true;
        observed.composer = Some("");
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(500),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.content_seq = 8;
        observed.idle = false;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(600),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.idle = true;
        observed.composer = Some("draft after modal");
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(700),
                DELAY
            ),
            ProbeAction::Wait
        );
        observed.composer = Some("");
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(800),
                DELAY
            ),
            ProbeAction::Verified(SAVED.as_bytes().try_into().unwrap())
        );
        assert!(probe.is_none());
    }

    #[test]
    fn unclosed_modal_or_unknown_status_expires_without_verification() {
        let now = Instant::now();
        let mut probe = submitted(now);
        let mut observed = observation("unrecognized status format");
        observed.content_seq = 6;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::Wait
        );
        assert!(matches!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_secs(6),
                DELAY
            ),
            ProbeAction::Failed(_)
        ));
        let mut probe = submitted(now);
        let screen = format!("› /status\nSession: {SAVED}\n");
        observed.screen = &screen;
        observed.clean = false;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::DismissStatus
        );
        assert!(matches!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_secs(6),
                DELAY
            ),
            ProbeAction::Failed(_)
        ));
    }

    #[test]
    fn changed_owner_input_or_runtime_generation_cannot_reuse_probe() {
        let now = Instant::now();
        let mut probe = submitted(now);
        let mut observed = observation("");
        observed.owner_input_ms = Some(123);
        assert!(matches!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(400),
                DELAY
            ),
            ProbeAction::Failed(_)
        ));
        observed.generation += 1;
        assert_eq!(
            advance_probe(
                &mut probe,
                &observed,
                SAVED,
                now + Duration::from_millis(500),
                DELAY
            ),
            ProbeAction::Wait
        );
        assert!(probe.is_none());
    }
}
