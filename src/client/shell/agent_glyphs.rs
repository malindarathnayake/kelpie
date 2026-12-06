//! Agent glyphs for the sidebar `agent_glyph` token (`[ui.sidebar] agent_glyphs`).
//!
//! Glyphs come from this compiled table, keyed by the canonical agent label the
//! server reports, so an agent cannot put its own text into the column.

use crate::config::AgentGlyphMode;

/// One supported agent's glyph: canonical label, Unicode glyph, ASCII fallback.
pub(super) struct AgentGlyph {
    pub(super) label: &'static str,
    pub(super) unicode: &'static str,
    pub(super) ascii: &'static str,
}

/// One row per `detect::Agent::ALL` label. Every glyph is one cell wide, from the
/// Basic Multilingual Plane, and not a Private Use Area code point.
pub(super) const AGENT_GLYPHS: [AgentGlyph; 15] = [
    glyph("claude", "✻", "*"),
    glyph("codex", "⌬", "x"),
    glyph("agy", "↥", "^"),
    glyph("cursor", "⌖", ">"),
    glyph("grok", "⊘", "/"),
    glyph("copilot", "⍟", "@"),
    glyph("opencode", "⌗", "#"),
    glyph("gemini", "✦", "+"),
    glyph("pi", "π", "p"),
    glyph("hermes", "☿", "h"),
    glyph("amp", "∿", "~"),
    glyph("cline", "⌇", "|"),
    glyph("kiro", "⟡", "k"),
    glyph("qwen", "ℚ", "q"),
    glyph("muse", "ℳ", "m"),
];

const fn glyph(label: &'static str, unicode: &'static str, ascii: &'static str) -> AgentGlyph {
    AgentGlyph {
        label,
        unicode,
        ascii,
    }
}

/// The blank cell drawn for an unknown, self-reported or retired agent label, or
/// for no agent, so names stay aligned.
pub(super) const BLANK_AGENT_GLYPH: &str = " ";

/// The `agent_glyph` value for an agent label: `None` while glyphs are off, the
/// agent's glyph for a supported agent, otherwise a blank cell. Runs once per
/// sidebar row per frame: a scan of a static table, without allocation.
pub(super) fn agent_glyph(mode: AgentGlyphMode, agent: Option<&str>) -> Option<&'static str> {
    if !mode.enabled() {
        return None;
    }
    let Some(agent) = agent.map(str::trim) else {
        return Some(BLANK_AGENT_GLYPH);
    };
    let entry = AGENT_GLYPHS
        .iter()
        .find(|entry| entry.label.eq_ignore_ascii_case(agent));
    Some(match (entry, mode) {
        (Some(entry), AgentGlyphMode::Ascii) => entry.ascii,
        (Some(entry), _) => entry.unicode,
        (None, _) => BLANK_AGENT_GLYPH,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    /// Status, delegation and git glyphs the sidebar already draws.
    const RESERVED: [&str; 10] = ["●", "○", "·", "×", "◐", "✓", "◉", "◈", "↑", "↓"];

    #[test]
    fn table_has_one_row_per_supported_agent() {
        let mut labels = AGENT_GLYPHS
            .iter()
            .map(|entry| entry.label)
            .collect::<Vec<_>>();
        labels.sort_unstable();
        let mut expected = crate::detect::Agent::ALL
            .into_iter()
            .map(crate::detect::agent_label)
            .collect::<Vec<_>>();
        expected.sort_unstable();
        assert_eq!(labels, expected);
    }

    #[test]
    fn glyphs_and_fallbacks_are_distinct_single_cells() {
        for (name, pick) in [
            (
                "unicode",
                (|entry: &AgentGlyph| entry.unicode) as fn(&AgentGlyph) -> &str,
            ),
            ("ascii", |entry: &AgentGlyph| entry.ascii),
        ] {
            let mut values = AGENT_GLYPHS.iter().map(pick).collect::<Vec<_>>();
            values.sort_unstable();
            values.dedup();
            assert_eq!(values.len(), AGENT_GLYPHS.len(), "{name} values repeat");
        }
        for entry in &AGENT_GLYPHS {
            for value in [entry.unicode, entry.ascii] {
                assert_eq!(value.width(), 1, "{value} must be one cell");
                assert_eq!(value.chars().count(), 1, "{value} must be one code point");
                assert!(
                    !RESERVED.contains(&value),
                    "{value} is already a sidebar mark"
                );
            }
            let glyph = entry.unicode.chars().next().expect("one code point");
            assert!(u32::from(glyph) <= 0xFFFF, "{glyph} must be in the BMP");
            assert!(
                !(0xE000..=0xF8FF).contains(&u32::from(glyph)),
                "{glyph} must not be a Private Use Area code point"
            );
            assert!(
                !entry.unicode.contains('\u{FE0F}'),
                "{glyph}: no emoji selector"
            );
            let fallback = entry.ascii.chars().next().expect("one code point");
            assert!(
                fallback.is_ascii_graphic(),
                "{fallback} must be printable ASCII"
            );
        }
    }

    /// East Asian Width of each glyph, from Unicode 15.0 EastAsianWidth.txt.
    /// `unicode-width` cannot check this: its CJK width treats some Ambiguous
    /// characters, π among them, as narrow. "A" (Ambiguous) glyphs take two cells
    /// in terminals that treat ambiguous characters as wide; the docs name them
    /// and point to `ascii`.
    const EAST_ASIAN_WIDTH: [(&str, &str); 15] = [
        ("✻", "N"),
        ("⌬", "N"),
        ("↥", "N"),
        ("⌖", "N"),
        ("⊘", "N"),
        ("⍟", "N"),
        ("⌗", "N"),
        ("✦", "N"),
        ("π", "A"),
        ("☿", "N"),
        ("∿", "N"),
        ("⌇", "N"),
        ("⟡", "N"),
        ("ℚ", "N"),
        ("ℳ", "N"),
    ];

    #[test]
    fn only_the_documented_glyphs_are_east_asian_ambiguous() {
        let mut listed = EAST_ASIAN_WIDTH
            .iter()
            .map(|(glyph, _)| *glyph)
            .collect::<Vec<_>>();
        let mut table = AGENT_GLYPHS
            .iter()
            .map(|entry| entry.unicode)
            .collect::<Vec<_>>();
        listed.sort_unstable();
        table.sort_unstable();
        assert_eq!(listed, table, "every glyph has an East Asian Width entry");
        let ambiguous = EAST_ASIAN_WIDTH
            .iter()
            .filter(|(_, width)| *width == "A")
            .map(|(glyph, _)| *glyph)
            .collect::<Vec<_>>();
        assert_eq!(ambiguous, ["π"], "the docs name exactly these glyphs");
    }

    #[test]
    fn lookup_follows_mode_and_blanks_unknown_labels() {
        assert_eq!(
            agent_glyph(AgentGlyphMode::Unicode, Some("claude")),
            Some("✻")
        );
        assert_eq!(
            agent_glyph(AgentGlyphMode::Unicode, Some(" Codex ")),
            Some("⌬")
        );
        assert_eq!(agent_glyph(AgentGlyphMode::Ascii, Some("AGY")), Some("^"));
        for label in [Some("aider"), Some("droid"), Some(""), None] {
            for mode in [AgentGlyphMode::Unicode, AgentGlyphMode::Ascii] {
                assert_eq!(agent_glyph(mode, label), Some(BLANK_AGENT_GLYPH));
            }
        }
        for label in [Some("claude"), Some("aider"), None] {
            assert_eq!(agent_glyph(AgentGlyphMode::Off, label), None);
        }
    }
}
