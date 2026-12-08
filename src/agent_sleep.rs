//! Durable conversation state and pure decisions for releasing an inactive runtime.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SleepingAgent {
    pub source: String,
    pub agent: String,
    pub session_ref: crate::agent_resume::AgentSessionRef,
    pub resume_argv: Vec<String>,
    pub slept_at_ms: u64,
    #[serde(default)]
    pub terminal_title: Option<String>,
    #[serde(default)]
    pub cleanup_processes: Vec<(u32, u64)>,
    /// Shared runtimes and their observed children must never enter a cleanup union.
    #[serde(default)]
    pub protected_processes: Vec<(u32, u64)>,
    #[serde(default)]
    pub cleanup_uncertain: bool,
    /// Wake tracking is bounded to one process snapshot per second.
    #[serde(skip)]
    pub next_cleanup_scan: Option<std::time::Instant>,
    /// Kept only in memory. Native conversation history remains the durable transcript.
    #[serde(skip)]
    pub screen_text: String,
}

impl SleepingAgent {
    pub(crate) fn persisted_session(&self) -> Option<crate::agent_resume::PersistedAgentSession> {
        crate::agent_resume::session_ref_from_snapshot(
            &self.source,
            &self.agent,
            self.session_ref.kind,
            &self.session_ref.value,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SleepPhase {
    Asleep,
    /// Verify the still-running frontend before saving or stopping anything.
    Checking {
        generation: u64,
        root: (u32, u64),
        frontend: (u32, u64),
        input_at_start: Option<u64>,
        started_at_ms: u64,
        deadline: std::time::Instant,
        session: Option<[u8; 36]>,
        cancelled: bool,
        next_check_at: std::time::Instant,
    },
    Waking {
        generation: u64,
        verified: bool,
        ready: bool,
        deadline: std::time::Instant,
        started_at_ms: u64,
    },
}

/// Ephemeral native UI query for Codex versions that omit SessionStart on resume.
/// It belongs to one waking runtime and is never persisted or reused after respawn.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NativeResumeProbe {
    pub generation: u64,
    pub owner_input_ms: Option<u64>,
    pub baseline_status_blocks: usize,
    pub dimensions: (u16, u16),
    pub observed_session: Option<[u8; 36]>,
    pub next_check_at: std::time::Instant,
    pub stage: NativeResumeProbeStage,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum NativeResumeProbeStage {
    Clearing {
        output_after_seq: u64,
    },
    Typing {
        echo_after_seq: u64,
        enter_after: std::time::Instant,
        deadline: std::time::Instant,
    },
    TypingKeymap {
        echo_after_seq: u64,
        enter_after: std::time::Instant,
        deadline: std::time::Instant,
    },
    AwaitingKeymap {
        output_after_seq: u64,
        deadline: std::time::Instant,
    },
    FilteringKeymap {
        output_after_seq: u64,
        deadline: std::time::Instant,
    },
    ClosingKeymap {
        output_after_seq: u64,
        deadline: std::time::Instant,
    },
    ClearingDisplay {
        output_after_seq: u64,
        deadline: std::time::Instant,
    },
    Awaiting {
        output_after_seq: u64,
        deadline: std::time::Instant,
    },
    StatusSessionTab {
        output_after_seq: u64,
        deadline: std::time::Instant,
    },
    Dismissing {
        output_after_seq: u64,
        deadline: std::time::Instant,
    },
}

/// Official native integrations use Unix nanoseconds (shell), Unix milliseconds
/// (Claude PowerShell), or .NET ticks (Codex PowerShell). Reject pre-launch reports.
pub(crate) fn report_is_fresh(seq: Option<u64>, started_at_ms: u64, now_ms: u64) -> bool {
    let Some(seq) = seq else {
        return false;
    };
    let ms = if seq >= 1_000_000_000_000_000_000 {
        seq / 1_000_000
    } else if seq >= 621_355_968_000_000_000 {
        (seq - 621_355_968_000_000_000) / 10_000
    } else {
        seq
    };
    ms >= started_at_ms && ms <= now_ms.saturating_add(5_000)
}

#[derive(Debug, Default)]
pub(crate) struct IdleClock {
    since_ms: Option<u64>,
    last_owner_input_ms: Option<u64>,
    /// Set when a due terminal was inspected and found ineligible. The inspection
    /// snapshots the process table, so it is not repeated on every check.
    retry_at_ms: Option<u64>,
}

/// How long a due but ineligible terminal waits before it is inspected again.
pub(crate) const SLEEP_RETRY_MS: u64 = 3_600_000;

impl IdleClock {
    /// The terminal stays idle, but this attempt could not put it to sleep.
    pub(crate) fn defer(&mut self, now_ms: u64) {
        self.retry_at_ms = Some(now_ms.saturating_add(SLEEP_RETRY_MS));
    }

    /// A verified local status query is maintenance, not user/agent work.
    pub(crate) fn acknowledge_identity_check(&mut self, observed_stamp: Option<u64>) {
        self.last_owner_input_ms = observed_stamp;
    }
    /// Presentation redraws deliberately do not reset an otherwise continuous idle period.
    pub(crate) fn observe(&mut self, idle: bool, owner_input: Option<u64>, now_ms: u64) {
        if !idle {
            self.since_ms = None;
            self.retry_at_ms = None;
        } else if self.since_ms.is_none() || self.last_owner_input_ms != owner_input {
            self.since_ms = Some(now_ms);
            self.retry_at_ms = None;
        }
        self.last_owner_input_ms = owner_input;
    }

    pub(crate) fn due(&self, after_hours: u32, now_ms: u64) -> bool {
        after_hours != 0
            && self.retry_at_ms.is_none_or(|retry| now_ms >= retry)
            && self.since_ms.is_some_and(|since| {
                now_ms.saturating_sub(since) >= u64::from(after_hours) * 3_600_000
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_clock_uses_semantic_idle_and_resets_for_work_or_owner_input() {
        let mut clock = IdleClock::default();
        clock.observe(true, Some(10), 100);
        clock.observe(true, Some(10), 3_600_099);
        assert!(!clock.due(1, 3_600_099));
        assert!(clock.due(1, 3_600_100));
        assert!(!clock.due(0, u64::MAX));
        clock.observe(true, Some(3_600_100), 3_600_100);
        assert!(!clock.due(1, 3_600_101));
        clock.observe(false, Some(3_600_100), 3_600_102);
        assert!(!clock.due(1, u64::MAX));
    }

    #[test]
    fn deferred_sleep_clock_waits_for_the_retry_and_restarts_with_new_activity() {
        let mut clock = IdleClock::default();
        clock.observe(true, Some(10), 100);
        let due_at = 100 + 3_600_000;
        assert!(clock.due(1, due_at));
        clock.defer(due_at);
        // Continued idleness alone does not bring the retry forward.
        clock.observe(true, Some(10), due_at + 60_000);
        assert!(!clock.due(1, due_at + SLEEP_RETRY_MS - 1));
        assert!(clock.due(1, due_at + SLEEP_RETRY_MS));
        // Work or owner input starts a new idle period with no pending retry. A
        // 1-hour interval ends before the 1-hour retry armed two hours later would.
        let start = due_at + SLEEP_RETRY_MS;
        clock.defer(start + 2 * 3_600_000);
        clock.observe(false, Some(10), start + 1);
        clock.observe(true, Some(10), start + 2);
        assert!(clock.due(1, start + 2 + 3_600_000));
        clock.defer(start + 4 * 3_600_000);
        clock.observe(true, Some(11), start + 3);
        assert!(clock.due(1, start + 3 + 3_600_000));
    }

    #[test]
    fn sleep_clock_does_not_expire_after_wall_clock_moves_backwards() {
        let mut clock = IdleClock::default();
        clock.observe(true, None, 100_000);
        assert!(!clock.due(24, 1));
    }

    #[test]
    fn sleep_clock_restarts_a_full_interval_after_work_finishes() {
        let mut clock = IdleClock::default();
        clock.observe(true, None, 10);
        clock.observe(false, None, 86_400_009);
        clock.observe(true, None, 86_400_010);
        assert!(!clock.due(24, 172_800_009));
        assert!(clock.due(24, 172_800_010));
    }

    #[test]
    fn sleep_clock_never_expires_before_an_idle_observation() {
        let mut clock = IdleClock::default();
        assert!(!clock.due(24, u64::MAX));
        clock.observe(false, Some(1), 1);
        assert!(!clock.due(24, u64::MAX));
        clock.observe(true, Some(1), 2);
        assert!(clock.due(24, 86_400_002));
        clock.observe(true, Some(86_400_003), 86_400_003);
        assert!(!clock.due(24, 86_400_003));
    }

    #[test]
    fn sleeping_conversation_serialization_keeps_identity_but_not_terminal_text() {
        let sleeping = SleepingAgent {
            source: "kelpie:codex".into(),
            agent: "codex".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("saved-conversation").unwrap(),
            resume_argv: vec!["codex".into(), "resume".into(), "saved-conversation".into()],
            slept_at_ms: 1234,
            terminal_title: Some("Review the feature".into()),
            cleanup_processes: Vec::new(),
            protected_processes: Vec::new(),
            cleanup_uncertain: false,
            next_cleanup_scan: None,
            screen_text: "private terminal output".into(),
        };
        let json = serde_json::to_string(&sleeping).unwrap();
        assert!(!json.contains("private terminal output"));
        assert!(!json.contains("screen_text"));
        let restored: SleepingAgent = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.session_ref, sleeping.session_ref);
        assert_eq!(restored.resume_argv, sleeping.resume_argv);
        assert_eq!(restored.terminal_title, sleeping.terminal_title);
        assert!(restored.screen_text.is_empty());
        assert!(restored.persisted_session().is_some());
    }

    #[test]
    fn native_report_freshness_accepts_all_shipped_timestamp_units() {
        let start = 1_800_000_000_000;
        for seq in [
            start,
            start * 1_000_000,
            start * 10_000 + 621_355_968_000_000_000,
        ] {
            assert!(report_is_fresh(Some(seq), start, start + 100));
        }
        assert!(!report_is_fresh(None, start, start + 100));
        assert!(!report_is_fresh(Some(start - 1), start, start + 100));
        assert!(!report_is_fresh(
            Some((start - 1) * 1_000_000),
            start,
            start + 100
        ));
        assert!(!report_is_fresh(
            Some((start - 1) * 10_000 + 621_355_968_000_000_000),
            start,
            start + 100
        ));
        assert!(!report_is_fresh(Some(start + 5_101), start, start + 100));
    }
}
