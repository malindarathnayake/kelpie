//! Built-in per-agent profiles for supervisor writes and draft detection.
//! Static, no config.
#![allow(dead_code)] // callers are wired in later units

use crate::detect::Agent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxShape {
    /// Rule / input row / rule. `idle_footer`, when set, is the footer text the agent
    /// shows directly under the box only while the box is empty; it then proves Clean
    /// on its own, because that agent's placeholder is not faint.
    RuleBox {
        glyphs: &'static [char],
        idle_footer: Option<&'static str>,
    },
    LastGlyphLine {
        glyph: char,
    },
    BackgroundBand {
        rgb: (u8, u8, u8),
        glyph: char,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileKey {
    Esc,
    CtrlU,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetEvidenceMode {
    Immediate,
    OnNextPrompt,
}

/// Whether "restart agents" may exit and resume this agent in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartSupport {
    /// Exit text and resume command verified; restart is offered.
    Supported,
    /// Profile data is present but restart stays off until a live smoke test of the
    /// agent's exit command and resume has run.
    PendingLiveTest,
    /// The exit command is not researched; restart is never offered.
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentProfile {
    pub agent: Agent,
    pub box_shape: BoxShape,
    pub submit_enter_delay_ms: u64,
    pub interrupt: ProfileKey,
    pub clear_key: Option<ProfileKey>,
    pub reset_text: Option<&'static str>,
    pub reset_evidence: ResetEvidenceMode,
    pub restores_on_interrupt: bool,
    pub prompt_ack: bool,
    pub supports_answer: bool,
    /// `agent.interrupt` works for this agent. agy: its draft reads Clean only
    /// with the idle footer, which a working agy never shows (0.3.5 spec 05).
    pub supports_interrupt: bool,
    /// The agent's documented exit command, typed into a clean prompt by "restart agents"
    /// (never ctrl+c or ctrl+d). None when not researched.
    pub exit_text: Option<&'static str>,
    pub restart: RestartSupport,
}

static CLAUDE: AgentProfile = AgentProfile {
    agent: Agent::Claude,
    box_shape: BoxShape::RuleBox {
        glyphs: &['\u{276F}', '>'],
        idle_footer: None,
    },
    submit_enter_delay_ms: 300,
    interrupt: ProfileKey::Esc,
    // Claude 2.1.299: Ctrl+U cleared only the last line of a two-line restored draft.
    // No verified whole-draft clear key, so clearing remains unsupported.
    clear_key: None,
    reset_text: Some("/clear"),
    reset_evidence: ResetEvidenceMode::Immediate,
    restores_on_interrupt: true,
    prompt_ack: true,
    supports_answer: true,
    supports_interrupt: true,
    exit_text: Some("/exit"),
    restart: RestartSupport::Supported,
};

static CODEX: AgentProfile = AgentProfile {
    agent: Agent::Codex,
    box_shape: BoxShape::LastGlyphLine { glyph: '\u{203A}' },
    submit_enter_delay_ms: 300,
    interrupt: ProfileKey::Esc,
    clear_key: Some(ProfileKey::CtrlU),
    reset_text: Some("/clear"),
    reset_evidence: ResetEvidenceMode::OnNextPrompt,
    restores_on_interrupt: false,
    prompt_ack: true,
    supports_answer: false,
    supports_interrupt: true,
    exit_text: Some("/quit"),
    restart: RestartSupport::Supported,
};

static CURSOR: AgentProfile = AgentProfile {
    agent: Agent::Cursor,
    box_shape: BoxShape::BackgroundBand {
        rgb: (21, 21, 21),
        glyph: '\u{2192}',
    },
    submit_enter_delay_ms: 300,
    interrupt: ProfileKey::Esc,
    clear_key: Some(ProfileKey::CtrlU),
    reset_text: Some("/clear"),
    reset_evidence: ResetEvidenceMode::OnNextPrompt,
    restores_on_interrupt: true,
    prompt_ack: true,
    supports_answer: false,
    supports_interrupt: true,
    exit_text: None,
    restart: RestartSupport::Unsupported,
};

/// Antigravity CLI 1.5.20 (full-screen mode), from idle ConPTY captures: a `>` input row
/// between full-width rules. The empty-box placeholder ("Auto mode: ...") is drawn in a
/// theme grey, not faint, so only the "? for shortcuts" footer, shown only while the box
/// is empty, proves Clean. Ctrl+U deletes one line, so there is no whole-draft clear key.
/// `/clear` (alias `/new`) starts a new conversation; the integration hook reports the new
/// conversation id on the next model call. Interrupt restore is unverified.
static AGY: AgentProfile = AgentProfile {
    agent: Agent::Antigravity,
    box_shape: BoxShape::RuleBox {
        glyphs: &['>'],
        idle_footer: Some("? for shortcuts"),
    },
    submit_enter_delay_ms: 300,
    interrupt: ProfileKey::Esc,
    clear_key: None,
    reset_text: Some("/clear"),
    reset_evidence: ResetEvidenceMode::OnNextPrompt,
    restores_on_interrupt: false,
    prompt_ack: true,
    supports_answer: false,
    supports_interrupt: false,
    exit_text: Some("/exit"),
    restart: RestartSupport::PendingLiveTest,
};

pub fn profile_for(agent: Agent) -> Option<&'static AgentProfile> {
    match agent {
        Agent::Claude => Some(&CLAUDE),
        Agent::Codex => Some(&CODEX),
        Agent::Cursor => Some(&CURSOR),
        Agent::Antigravity => Some(&AGY),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_for_is_some_exactly_for_claude_codex_cursor_agy() {
        let mut some = 0;
        for a in Agent::ALL {
            let expected = matches!(
                a,
                Agent::Claude | Agent::Codex | Agent::Cursor | Agent::Antigravity
            );
            let got = profile_for(a);
            assert_eq!(got.is_some(), expected, "{a:?}");
            if let Some(p) = got {
                some += 1;
                assert_eq!(p.agent, a);
            }
        }
        assert_eq!(some, 4);
    }

    #[test]
    fn claude_profile_values() {
        let expected = AgentProfile {
            agent: Agent::Claude,
            box_shape: BoxShape::RuleBox {
                glyphs: &['\u{276F}', '>'],
                idle_footer: None,
            },
            submit_enter_delay_ms: 300,
            interrupt: ProfileKey::Esc,
            clear_key: None,
            reset_text: Some("/clear"),
            reset_evidence: ResetEvidenceMode::Immediate,
            restores_on_interrupt: true,
            prompt_ack: true,
            supports_answer: true,
            supports_interrupt: true,
            exit_text: Some("/exit"),
            restart: RestartSupport::Supported,
        };
        assert_eq!(profile_for(Agent::Claude), Some(&expected));
    }

    #[test]
    fn codex_profile_values() {
        let expected = AgentProfile {
            agent: Agent::Codex,
            box_shape: BoxShape::LastGlyphLine { glyph: '\u{203A}' },
            submit_enter_delay_ms: 300,
            interrupt: ProfileKey::Esc,
            clear_key: Some(ProfileKey::CtrlU),
            reset_text: Some("/clear"),
            reset_evidence: ResetEvidenceMode::OnNextPrompt,
            restores_on_interrupt: false,
            prompt_ack: true,
            supports_answer: false,
            supports_interrupt: true,
            exit_text: Some("/quit"),
            restart: RestartSupport::Supported,
        };
        assert_eq!(profile_for(Agent::Codex), Some(&expected));
    }

    #[test]
    fn cursor_profile_values() {
        let expected = AgentProfile {
            agent: Agent::Cursor,
            box_shape: BoxShape::BackgroundBand {
                rgb: (21, 21, 21),
                glyph: '\u{2192}',
            },
            submit_enter_delay_ms: 300,
            interrupt: ProfileKey::Esc,
            clear_key: Some(ProfileKey::CtrlU),
            reset_text: Some("/clear"),
            reset_evidence: ResetEvidenceMode::OnNextPrompt,
            restores_on_interrupt: true,
            prompt_ack: true,
            supports_answer: false,
            supports_interrupt: true,
            exit_text: None,
            restart: RestartSupport::Unsupported,
        };
        assert_eq!(profile_for(Agent::Cursor), Some(&expected));
    }

    #[test]
    fn agy_profile_values() {
        let expected = AgentProfile {
            agent: Agent::Antigravity,
            box_shape: BoxShape::RuleBox {
                glyphs: &['>'],
                idle_footer: Some("? for shortcuts"),
            },
            submit_enter_delay_ms: 300,
            interrupt: ProfileKey::Esc,
            clear_key: None,
            reset_text: Some("/clear"),
            reset_evidence: ResetEvidenceMode::OnNextPrompt,
            restores_on_interrupt: false,
            prompt_ack: true,
            supports_answer: false,
            supports_interrupt: false,
            exit_text: Some("/exit"),
            restart: RestartSupport::PendingLiveTest,
        };
        assert_eq!(profile_for(Agent::Antigravity), Some(&expected));
    }
}
