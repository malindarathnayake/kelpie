/// Record of the keyboard modes a pane's app requested, kept so an agent's
/// exit can restore the shell's keyboard state and an update handoff can
/// replay the Kitty keyboard stack into the new server. It is never consulted
/// for live input: libghostty owns keyboard state and encoding.
///
/// It mirrors libghostty: each screen (primary and alternate) has its own flag
/// stack (`Screen.kitty_keyboard` in vendor/libghostty-vt/src/terminal/
/// Screen.zig), modes 47, 1047 and 1049 switch screens (also through XTRESTORE
/// of a saved mode), RIS returns to an empty primary screen, and the escape and
/// CSI parse follows libghostty's Parser.zig and parse_table.zig. libghostty's
/// allocation-failure fallbacks that replace or drop the alternate screen are
/// not mirrored.
#[derive(Debug, Clone, Default)]
pub(crate) struct KittyKeyboardTracker {
    parser: SequenceParser,
    primary: FlagStack,
    alternate: FlagStack,
    alternate_active: bool,
    screen_modes: ScreenModes,
    modify_other_keys_level: u8,
}

/// libghostty keeps a fixed ring of 8 kitty flag entries, the current flags
/// included, and a push past that evicts the oldest (`FlagStack.len` in
/// vendor/libghostty-vt/src/terminal/kitty/key.zig). The tracker mirrors it:
/// at most 7 earlier entries, oldest dropped first.
const MAX_PUSHED_FLAGS: usize = 7;
/// A pop of the ring's length or more resets the whole ring.
const FLAG_RING_LEN: u16 = 8;
/// Kitty flags are 5 bits; libghostty ignores a push or set of a larger value.
const MAX_KITTY_FLAGS: u16 = 31;
/// libghostty's `Parser.MAX_PARAMS` and `Parser.MAX_INTERMEDIATE`.
const MAX_CSI_PARAMS: usize = 24;
const MAX_CSI_INTERMEDIATES: usize = 4;

/// One screen's kitty flags: the current entry and the entries pushed below it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FlagStack {
    stack: Vec<u16>,
    flags: u16,
}

impl FlagStack {
    fn push(&mut self, flags: u16) {
        if self.stack.len() >= MAX_PUSHED_FLAGS {
            self.stack.remove(0);
        }
        self.stack.push(self.flags);
        self.flags = flags;
    }

    /// libghostty clears each popped ring entry, so popping past the bottom
    /// finds no flags.
    fn pop(&mut self, count: u16) {
        if count >= FLAG_RING_LEN {
            *self = Self::default();
            return;
        }
        for _ in 0..count {
            self.flags = self.stack.pop().unwrap_or(0);
        }
    }
}

/// Values and XTSAVE copies of the screen-switching DEC modes 47, 1047, 1049.
#[derive(Debug, Clone, Copy, Default)]
struct ScreenModes {
    values: [bool; 3],
    saved: [bool; 3],
}

fn screen_mode_index(mode: u16) -> Option<usize> {
    match mode {
        47 => Some(0),
        1047 => Some(1),
        1049 => Some(2),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ParseState {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    /// `dcs_passthrough` and `dcs_ignore`: every byte but CAN, SUB and ESC
    /// is payload there, 8-bit C1 controls included.
    DcsString,
    OscString,
    SosPmApcString,
}

impl ParseState {
    /// Whether an 8-bit C1 control takes libghostty's "anywhere" transition
    /// in this state. Ground decodes UTF-8 instead, and OSC and DCS payload
    /// states keep high bytes as data (the overrides in parse_table.zig); APC,
    /// SOS and PM strings and the DCS header states do not override them.
    fn takes_c1_controls(self) -> bool {
        !matches!(self, Self::Ground | Self::DcsString | Self::OscString)
    }
}

/// The part of libghostty's VT parser the tracker needs: escape and CSI
/// sequences, with C0 controls executed inside them and CAN, SUB and ESC
/// ending them, and the OSC, DCS, APC, SOS and PM string states, which never
/// dispatch a CSI but decide whether an 8-bit C1 control starts one
/// (vendor/libghostty-vt/src/terminal/parse_table.zig).
#[derive(Debug, Clone, Default)]
struct SequenceParser {
    state: ParseState,
    intermediates: Vec<u8>,
    params: Vec<u16>,
    param: u16,
    param_has_digits: bool,
    colon_separated: bool,
}

/// One dispatched CSI sequence.
struct Csi<'a> {
    intermediates: &'a [u8],
    params: &'a [u16],
    final_byte: u8,
}

/// What one byte did to the parser.
enum ParseEvent {
    None,
    FullReset,
    Csi(u8),
}

impl SequenceParser {
    fn clear(&mut self) {
        self.intermediates.clear();
        self.params.clear();
        self.param = 0;
        self.param_has_digits = false;
        self.colon_separated = false;
    }

    fn collect(&mut self, byte: u8) {
        if self.intermediates.len() < MAX_CSI_INTERMEDIATES {
            self.intermediates.push(byte);
        }
    }

    fn param(&mut self, byte: u8) {
        if self.params.len() >= MAX_CSI_PARAMS {
            return;
        }
        if byte == b';' || byte == b':' {
            self.params.push(self.param);
            self.colon_separated |= byte == b':';
            self.param = 0;
            self.param_has_digits = false;
        } else {
            self.param = self
                .param
                .saturating_mul(10)
                .saturating_add(u16::from(byte - b'0'));
            self.param_has_digits = true;
        }
    }

    /// Finishes the CSI like libghostty's `csi_dispatch` action; `None` when
    /// libghostty drops it.
    fn dispatch(&mut self, final_byte: u8) -> Option<Csi<'_>> {
        if self.params.len() >= MAX_CSI_PARAMS {
            return None;
        }
        if self.param_has_digits {
            self.params.push(self.param);
        }
        if final_byte != b'm' && self.colon_separated {
            return None;
        }
        Some(Csi {
            intermediates: &self.intermediates,
            params: &self.params,
            final_byte,
        })
    }

    fn advance(&mut self, byte: u8) -> ParseEvent {
        use ParseState::*;
        // libghostty's "anywhere" transitions. In ground, bytes go through
        // UTF-8 decoding instead, so 8-bit C1 controls do nothing there.
        match byte {
            0x1b => {
                self.state = Escape;
                self.clear();
                return ParseEvent::None;
            }
            0x18 | 0x1a => {
                self.state = Ground;
                return ParseEvent::None;
            }
            0x80..=0x9f if self.state.takes_c1_controls() => {
                self.clear();
                self.state = match byte {
                    0x90 => DcsEntry,
                    0x98 | 0x9e | 0x9f => SosPmApcString,
                    0x9b => CsiEntry,
                    0x9d => OscString,
                    _ => Ground,
                };
                return ParseEvent::None;
            }
            _ => {}
        }
        match self.state {
            // BEL ends an OSC string; everything else in a string is data.
            OscString => {
                if byte == 0x07 {
                    self.state = Ground;
                }
                return ParseEvent::None;
            }
            DcsString | SosPmApcString => return ParseEvent::None,
            DcsEntry | DcsParam | DcsIntermediate => {
                self.advance_dcs_header(byte);
                return ParseEvent::None;
            }
            _ => {}
        }
        // Other C0 controls execute without leaving an escape or CSI; DEL and
        // the rest of the high half are ignored there.
        if !(0x20..0x7f).contains(&byte) {
            return ParseEvent::None;
        }
        match self.state {
            Ground => {}
            Escape => match byte {
                b'[' => {
                    self.clear();
                    self.state = CsiEntry;
                }
                0x20..=0x2f => self.state = EscapeIntermediate,
                b'P' => self.state = DcsEntry,
                b']' => self.state = OscString,
                b'X' | b'^' | b'_' => self.state = SosPmApcString,
                b'c' => {
                    self.state = Ground;
                    return ParseEvent::FullReset;
                }
                _ => self.state = Ground,
            },
            EscapeIntermediate => {
                if byte >= 0x30 {
                    self.state = Ground;
                }
            }
            CsiEntry => match byte {
                b'0'..=b'9' | b';' => {
                    self.param(byte);
                    self.state = CsiParam;
                }
                b':' => self.state = CsiIgnore,
                b'<'..=b'?' => {
                    self.collect(byte);
                    self.state = CsiParam;
                }
                0x20..=0x2f => {
                    self.collect(byte);
                    self.state = CsiIntermediate;
                }
                _ => {
                    self.state = Ground;
                    return ParseEvent::Csi(byte);
                }
            },
            CsiParam => match byte {
                b'0'..=b';' => self.param(byte),
                b'<'..=b'?' => self.state = CsiIgnore,
                0x20..=0x2f => {
                    self.collect(byte);
                    self.state = CsiIntermediate;
                }
                _ => {
                    self.state = Ground;
                    return ParseEvent::Csi(byte);
                }
            },
            CsiIntermediate => match byte {
                0x20..=0x2f => self.collect(byte),
                0x30..=0x3f => self.state = CsiIgnore,
                _ => {
                    self.state = Ground;
                    return ParseEvent::Csi(byte);
                }
            },
            CsiIgnore => {
                if byte >= 0x40 {
                    self.state = Ground;
                }
            }
            DcsEntry | DcsParam | DcsIntermediate | DcsString | OscString | SosPmApcString => {}
        }
        ParseEvent::None
    }

    /// libghostty's `dcs_entry`, `dcs_param` and `dcs_intermediate` states;
    /// bytes they do not list leave the state unchanged.
    fn advance_dcs_header(&mut self, byte: u8) {
        use ParseState::*;
        self.state = match (self.state, byte) {
            (DcsEntry | DcsParam, 0x20..=0x2f) => DcsIntermediate,
            (DcsEntry, 0x30..=0x39 | 0x3b..=0x3f) => DcsParam,
            (DcsParam, 0x30..=0x39 | 0x3b) => DcsParam,
            (DcsEntry | DcsParam, 0x3a) | (DcsParam, 0x3c..=0x3f) => DcsString,
            (DcsIntermediate, 0x20..=0x2f) => DcsIntermediate,
            (DcsIntermediate, 0x30..=0x3f) => DcsString,
            (_, 0x40..=0x7e) => DcsString,
            (state, _) => state,
        };
    }
}

impl KittyKeyboardTracker {
    pub(crate) fn observe(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            match self.parser.advance(byte) {
                ParseEvent::None => {}
                ParseEvent::FullReset => self.full_reset(),
                ParseEvent::Csi(final_byte) => {
                    let mut parser = std::mem::take(&mut self.parser);
                    if let Some(csi) = parser.dispatch(final_byte) {
                        self.apply_csi(&csi);
                    }
                    self.parser = parser;
                }
            }
        }
    }

    /// Sets the primary (shell) screen's flags and modifyOtherKeys to
    /// `snapshot`, or to no flags, an empty stack and modifyOtherKeys off when
    /// it is `None`, and empties the alternate screen's flags when it is
    /// showing, as the restore sequence does in libghostty. Setting the state
    /// directly instead of replaying sequences means no stack depth survives
    /// a reset. The restore sequence also ends any sequence a PTY read left
    /// unfinished, so the partial parse is dropped too.
    pub(crate) fn restore(&mut self, snapshot: Option<&KittyKeyboardSnapshot>) {
        let snapshot = snapshot.cloned().unwrap_or_default();
        self.primary = FlagStack {
            stack: snapshot.stack,
            flags: snapshot.flags,
        };
        if self.alternate_active {
            self.alternate = FlagStack::default();
        }
        self.modify_other_keys_level = snapshot.modify_other_keys_level;
        self.parser = SequenceParser::default();
    }

    /// The active screen's current flags, the value libghostty reports.
    #[cfg(test)]
    pub(crate) fn flags(&self) -> u16 {
        self.active().flags
    }

    #[cfg(test)]
    pub(crate) fn alternate_screen_active(&self) -> bool {
        self.alternate_active
    }

    #[cfg(test)]
    pub(crate) fn modify_other_keys_level(&self) -> u8 {
        self.modify_other_keys_level
    }

    /// The primary (shell) screen's keyboard state, for a later restore.
    pub(crate) fn snapshot(&self) -> KittyKeyboardSnapshot {
        KittyKeyboardSnapshot {
            stack: self.primary.stack.clone(),
            flags: self.primary.flags,
            modify_other_keys_level: self.modify_other_keys_level,
        }
    }

    #[cfg(any(test, unix))]
    fn active(&self) -> &FlagStack {
        if self.alternate_active {
            &self.alternate
        } else {
            &self.primary
        }
    }

    fn active_mut(&mut self) -> &mut FlagStack {
        if self.alternate_active {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    /// RIS: libghostty drops the alternate screen and resets the primary one
    /// and every mode, saved modes included.
    fn full_reset(&mut self) {
        let parser = std::mem::take(&mut self.parser);
        *self = Self {
            parser,
            ..Self::default()
        };
    }

    fn apply_csi(&mut self, csi: &Csi<'_>) {
        let [marker] = csi.intermediates else {
            return;
        };
        match (csi.final_byte, *marker) {
            (b'u', marker) => self.apply_kitty_keyboard(marker, csi.params),
            (b'h' | b'l', b'?') => {
                for &mode in csi.params {
                    self.set_screen_mode(mode, csi.final_byte == b'h');
                }
            }
            (b's', b'?') => {
                for &mode in csi.params {
                    if let Some(index) = screen_mode_index(mode) {
                        self.screen_modes.saved[index] = self.screen_modes.values[index];
                    }
                }
            }
            (b'r', b'?') => {
                for &mode in csi.params {
                    if let Some(index) = screen_mode_index(mode) {
                        let saved = self.screen_modes.saved[index];
                        self.set_screen_mode(mode, saved);
                    }
                }
            }
            (b'm', b'>') => self.observe_modify_other_keys(csi.params),
            (b'n', b'>') if csi.params == [4] => self.modify_other_keys_level = 0,
            _ => {}
        }
    }

    /// Mirrors libghostty's `switchScreenMode`: setting any of the three modes
    /// shows the alternate screen and resetting one shows the primary.
    fn set_screen_mode(&mut self, mode: u16, enabled: bool) {
        if let Some(index) = screen_mode_index(mode) {
            self.screen_modes.values[index] = enabled;
            self.alternate_active = enabled;
        }
    }

    /// Mirrors the kitty keyboard CSI handling in libghostty's stream.zig:
    /// `CSI = flags ; mode u` sets (1), adds (2) or removes (3) flags.
    fn apply_kitty_keyboard(&mut self, marker: u8, params: &[u16]) {
        match marker {
            b'>' => {
                let flags = match params {
                    [flags] if *flags > MAX_KITTY_FLAGS => return,
                    [flags] => *flags,
                    _ => 0,
                };
                self.active_mut().push(flags);
            }
            b'<' => {
                let count = match params {
                    [count] => *count,
                    _ => 1,
                };
                self.active_mut().pop(count);
            }
            b'=' => {
                let flags = params.first().copied().unwrap_or(0);
                if flags > MAX_KITTY_FLAGS {
                    return;
                }
                let current = &mut self.active_mut().flags;
                match params.get(1).copied().unwrap_or(1) {
                    1 => *current = flags,
                    2 => *current |= flags,
                    3 => *current &= !flags,
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Mirrors `CSI > Pp ; Pv m` in libghostty's stream.zig and
    /// stream_terminal.zig: every accepted form (no parameter, or resource 0,
    /// 1, 2 or 4 with at most one value) turns modifyOtherKeys mode 2 off,
    /// except `4;2`, which turns it on. Level 1 is kept for the replay only;
    /// libghostty treats it as off.
    fn observe_modify_other_keys(&mut self, params: &[u16]) {
        match params {
            [] | [0..=2] | [0..=2, _] | [4] => self.modify_other_keys_level = 0,
            [4, value @ (1 | 2)] => self.modify_other_keys_level = *value as u8,
            [4, _] => self.modify_other_keys_level = 0,
            _ => {}
        }
    }

    /// ANSI that rebuilds the active screen's keyboard state on a new
    /// terminal showing the same screen.
    #[cfg(unix)]
    pub(crate) fn replay_ansi(&self) -> Option<String> {
        let active = self.active();
        let ansi = KittyKeyboardSnapshot {
            stack: active.stack.clone(),
            flags: active.flags,
            modify_other_keys_level: self.modify_other_keys_level,
        }
        .restore_ansi();
        (!ansi.is_empty()).then_some(ansi)
    }

    /// ANSI that rebuilds the primary screen's kitty stack while the
    /// alternate screen is showing, to apply before the new terminal enters
    /// the alternate screen. `None` on the primary screen, where
    /// `replay_ansi` already covers it, or when the primary stack is empty.
    #[cfg(unix)]
    pub(crate) fn primary_replay_ansi(&self) -> Option<String> {
        if !self.alternate_active {
            return None;
        }
        let ansi = KittyKeyboardSnapshot {
            stack: self.primary.stack.clone(),
            flags: self.primary.flags,
            modify_other_keys_level: 0,
        }
        .restore_ansi();
        (!ansi.is_empty()).then_some(ansi)
    }
}

/// Kitty keyboard flags (with their push stack) and the modifyOtherKeys level
/// at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct KittyKeyboardSnapshot {
    stack: Vec<u16>,
    flags: u16,
    modify_other_keys_level: u8,
}

impl KittyKeyboardSnapshot {
    /// ANSI that rebuilds this state on a terminal whose kitty stack is empty,
    /// flags are 0 and modifyOtherKeys is off.
    pub(crate) fn restore_ansi(&self) -> String {
        let mut ansi = String::new();
        if self.stack.is_empty() {
            if self.flags != 0 {
                ansi.push_str(&format!("\x1b[={}u", self.flags));
            }
        } else {
            let baseline = self.stack[0];
            if baseline != 0 {
                ansi.push_str(&format!("\x1b[={baseline}u"));
            }
            for flags in self.stack.iter().skip(1).copied().chain([self.flags]) {
                ansi.push_str(&format!("\x1b[>{flags}u"));
            }
        }
        if self.modify_other_keys_level > 0 {
            ansi.push_str(&format!("\x1b[>4;{}m", self.modify_other_keys_level));
        }
        ansi
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_split_csi_sequences() {
        let mut tracker = KittyKeyboardTracker::default();

        tracker.observe(b"\x1b[>1u\x1b[>4;");
        tracker.observe(b"01m\x1b[>5u\x1b[<");
        tracker.observe(b"u");

        assert_eq!(tracker.flags(), 1);
        assert_eq!(tracker.primary.stack, vec![0]);
        assert_eq!(tracker.modify_other_keys_level(), 1);
        tracker.observe(b"\x1b[>5m\x1b[>4;1;1m");
        assert_eq!(tracker.modify_other_keys_level(), 1);
        tracker.observe(b"\x1b[>04n");
        assert_eq!(tracker.modify_other_keys_level(), 0);
    }

    #[test]
    fn push_stack_keeps_libghostty_depth_and_drops_the_oldest() {
        let mut tracker = KittyKeyboardTracker::default();
        for flags in 1..=20 {
            tracker.observe(format!("\x1b[>{flags}u").as_bytes());
        }

        assert_eq!(tracker.primary.stack.len(), MAX_PUSHED_FLAGS);
        assert_eq!(tracker.primary.stack, (13..=19).collect::<Vec<u16>>());
        assert_eq!(tracker.flags(), 20);
        tracker.observe(b"\x1b[<7u");
        assert_eq!(tracker.flags(), 13);
        assert!(tracker.primary.stack.is_empty());
    }

    #[test]
    fn restore_none_clears_a_deep_stack() {
        let mut tracker = KittyKeyboardTracker::default();
        tracker.observe(&b"\x1b[>1u".repeat(100));
        tracker.observe(b"\x1b[>4;2m");

        tracker.restore(None);

        assert_eq!(tracker.snapshot(), KittyKeyboardSnapshot::default());
        tracker.observe(b"\x1b[<u");
        assert_eq!(tracker.flags(), 0);
    }

    #[test]
    fn restore_drops_a_sequence_left_unfinished() {
        let mut tracker = KittyKeyboardTracker::default();
        tracker.observe(b"\x1b[=");

        tracker.restore(None);
        // libghostty sees the end of the split sequence as plain text.
        tracker.observe(b"5u");

        assert_eq!(tracker.flags(), 0);
    }

    #[test]
    fn eight_bit_controls_follow_libghostty_string_states() {
        let csi = [0x9b];
        for (prefix, expected) in [
            // APC, SOS and PM strings and DCS headers take an 8-bit CSI.
            (&b"\x1b_"[..], 1),
            (b"\x1bX", 1),
            (b"\x1b^", 1),
            (b"\x1b[\x98", 1),
            (b"\x1b[\x9e", 1),
            (b"\x1b[\x9f", 1),
            (b"\x1bP", 1),
            (b"\x1bP1;2", 1),
            (b"\x1bP$", 1),
            // OSC strings and DCS payloads keep it as data.
            (b"\x1b]", 0),
            (b"\x1b[\x9d", 0),
            (b"\x1bPq", 0),
            (b"\x1bP:", 0),
            (b"\x1b[\x90q", 0),
        ] {
            let mut tracker = KittyKeyboardTracker::default();
            tracker.observe(prefix);
            tracker.observe(&csi);
            tracker.observe(b"=1u");
            assert_eq!(tracker.flags(), expected, "after {prefix:?}");
        }
        // BEL ends an OSC string, so the next CSI applies.
        let mut tracker = KittyKeyboardTracker::default();
        tracker.observe(b"\x1b]0;title\x07\x1b[=1u");
        assert_eq!(tracker.flags(), 1);
    }

    #[test]
    fn set_mode_two_adds_and_mode_three_removes_flags() {
        let mut tracker = KittyKeyboardTracker::default();
        tracker.observe(b"\x1b[=1u\x1b[=2;2u");
        assert_eq!(tracker.flags(), 3);
        assert_eq!(tracker.snapshot().flags, 3);

        tracker.observe(b"\x1b[=3;3u");
        assert_eq!(tracker.flags(), 0);

        tracker.observe(b"\x1b[=5;1u\x1b[=4;3u\x1b[=8;4u\x1b[=32u");
        assert_eq!(tracker.flags(), 1);
    }

    #[test]
    fn alternate_screen_flags_never_reach_the_primary_snapshot() {
        let mut tracker = KittyKeyboardTracker::default();
        tracker.observe(b"\x1b[=1u");
        let shell = tracker.snapshot();

        // An agent pushes flags on the alternate screen and leaves it
        // without popping them.
        tracker.observe(b"\x1b[?1049h\x1b[>15u\x1b[>31u\x1b[?1049l");

        assert_eq!(tracker.snapshot(), shell);
        assert_eq!(tracker.flags(), 1);
        // The alternate screen keeps its own stack for the next visit.
        tracker.observe(b"\x1b[?1047h");
        assert_eq!(tracker.flags(), 31);
    }

    #[test]
    fn ris_clears_kitty_flags_stack_and_modify_other_keys() {
        let mut tracker = KittyKeyboardTracker::default();
        tracker.observe(b"\x1b[>1u\x1b[?1049h\x1b[>5u\x1b[>4;2m\x1bc");

        assert_eq!(tracker.flags(), 0);
        assert!(!tracker.alternate_screen_active());
        assert_eq!(tracker.snapshot(), KittyKeyboardSnapshot::default());
        assert_eq!(tracker.modify_other_keys_level(), 0);
        #[cfg(unix)]
        assert_eq!(tracker.replay_ansi(), None);
    }

    #[cfg(unix)]
    #[test]
    fn replays_the_primary_stack_only_while_the_alternate_screen_shows() {
        let mut tracker = KittyKeyboardTracker::default();
        tracker.observe(b"\x1b[=1u\x1b[>4;2m");
        assert_eq!(tracker.primary_replay_ansi(), None);

        tracker.observe(b"\x1b[?1049h\x1b[>7u");
        assert_eq!(tracker.primary_replay_ansi().as_deref(), Some("\x1b[=1u"));
        assert_eq!(tracker.replay_ansi().as_deref(), Some("\x1b[>7u\x1b[>4;2m"));
    }

    #[test]
    fn tracks_and_replays_exact_modify_other_keys_level() {
        let mut tracker = KittyKeyboardTracker::default();

        tracker.observe(b"\x1b[>4;1m");
        assert_eq!(tracker.modify_other_keys_level(), 1);
        #[cfg(unix)]
        assert_eq!(tracker.replay_ansi().as_deref(), Some("\x1b[>4;1m"));

        tracker.observe(b"\x1b[>4;2m");
        assert_eq!(tracker.modify_other_keys_level(), 2);
        tracker.observe(b"\x1b[>4;0m");
        assert_eq!(tracker.modify_other_keys_level(), 0);
    }

    #[test]
    fn every_accepted_modify_key_format_but_4_2_clears_mode_two() {
        for reset in ["", "0", "1", "2", "4", "0;1", "2;2", "4;0", "4;3"] {
            let mut tracker = KittyKeyboardTracker::default();
            tracker.observe(b"\x1b[>4;2m");
            tracker.observe(format!("\x1b[>{reset}m").as_bytes());
            assert_eq!(tracker.modify_other_keys_level(), 0, "CSI >{reset}m");
        }
        // libghostty ignores these, so mode 2 stays on.
        for ignored in ["3", "5", "4;2;1"] {
            let mut tracker = KittyKeyboardTracker::default();
            tracker.observe(b"\x1b[>4;2m");
            tracker.observe(format!("\x1b[>{ignored}m").as_bytes());
            assert_eq!(tracker.modify_other_keys_level(), 2, "CSI >{ignored}m");
        }
    }

    #[test]
    fn modify_other_keys_disable_clears_state_across_chunks() {
        for level in [1, 2] {
            for sequence in [b"\x1b[>4n".as_slice(), b"\x1b[>04n".as_slice()] {
                for split in 0..=sequence.len() {
                    let mut tracker = KittyKeyboardTracker::default();
                    tracker.observe(b"\x1b[>5u");
                    tracker.observe(format!("\x1b[>4;{level}m").as_bytes());
                    tracker.observe(b"\x1b[4n\x1b[>1n\x1b[>4;2n");
                    assert_eq!(tracker.modify_other_keys_level(), level);

                    tracker.observe(&sequence[..split]);
                    tracker.observe(&sequence[split..]);

                    assert_eq!(
                        tracker.modify_other_keys_level(),
                        0,
                        "mode {level}, sequence {sequence:?}, split {split}"
                    );
                    assert_eq!(tracker.flags(), 5);
                    assert_eq!(tracker.primary.stack, vec![0]);
                    #[cfg(unix)]
                    assert_eq!(tracker.replay_ansi().as_deref(), Some("\x1b[>5u"));
                }
            }
        }
    }
}
