//! The terminal modes that make a terminal send input on its own, as a pane's
//! output switches them, and the bytes that switch them back.
//!
//! A program that turns on mouse tracking, focus reporting, colour-scheme
//! notifications or a keyboard protocol and then exits without turning them
//! off (a crash, a kill, a skipped cleanup) leaves every terminal attached to
//! the pane generating those reports, and the shell that gets the pane back
//! reads them as typed text: `[555;18;32M` per mouse move at a PowerShell
//! prompt. tmux keeps the same state on the pane's screen. Here the server
//! remembers the modes as they stood while the shell last had the pane, and
//! when the pane falls back to its shell it writes the difference out through
//! the pane's own output (`pane::reset_modes_on_shell_return`), so the pane's
//! screen, its control clients and the terminals behind them all leave those
//! modes together.

/// DEC private modes that make a terminal send input by itself: mouse
/// tracking and its encodings, focus reporting, colour-scheme updates.
const TRACKED: [u16; 11] = [9, 1000, 1001, 1002, 1003, 1004, 1005, 1006, 1015, 1016, 2031];

/// Longest parameter string kept for one control sequence. Longer ones are no
/// mode switch this module knows, and are skipped without being stored.
const MAX_PARAMS: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct InputModes {
    /// One bit per `TRACKED` entry.
    dec: u16,
    alternate: bool,
    /// Depth of the kitty keyboard stack, main screen then alternate screen:
    /// the protocol keeps one stack per screen.
    kitty_depth: [u8; 2],
    /// Flags set with `CSI = flags u` while that screen's stack was empty.
    kitty_base: [u32; 2],
    modify_other_keys: u8,
}

impl InputModes {
    fn screen(&self) -> usize {
        usize::from(self.alternate)
    }

    /// The bytes that take a pane from `self` back to `baseline`: every
    /// tracked mode switched on since `baseline` goes off again, the kitty
    /// entries pushed since then are popped, modifyOtherKeys returns to its
    /// level. A mode switched off since `baseline` is left off, and the
    /// alternate screen is not touched.
    pub(crate) fn reset_to(&self, baseline: &InputModes) -> Vec<u8> {
        let mut out = Vec::new();
        let raised = self.dec & !baseline.dec;
        if raised != 0 {
            out.extend_from_slice(b"\x1b[?");
            let mut first = true;
            for (bit, mode) in TRACKED.iter().enumerate() {
                if raised & (1 << bit) != 0 {
                    if !first {
                        out.push(b';');
                    }
                    first = false;
                    out.extend_from_slice(mode.to_string().as_bytes());
                }
            }
            out.push(b'l');
        }
        let s = self.screen();
        if self.kitty_depth[s] > baseline.kitty_depth[s] {
            let pops = self.kitty_depth[s] - baseline.kitty_depth[s];
            out.extend_from_slice(format!("\x1b[<{}u", pops).as_bytes());
        } else if self.kitty_depth[s] == 0 && self.kitty_base[s] != baseline.kitty_base[s] {
            out.extend_from_slice(format!("\x1b[={};1u", baseline.kitty_base[s]).as_bytes());
        }
        if self.modify_other_keys != baseline.modify_other_keys {
            if baseline.modify_other_keys == 0 {
                out.extend_from_slice(b"\x1b[>4m");
            } else {
                out.extend_from_slice(format!("\x1b[>4;{}m", baseline.modify_other_keys).as_bytes());
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Csi,
    /// OSC, DCS, APC, PM or SOS body: skipped up to its terminator.
    String,
    StringEscape,
}

/// Follows one pane's output byte by byte and keeps its `InputModes`.
pub(crate) struct ModeScanner {
    state: State,
    prefix: u8,
    params: Vec<u8>,
    intermediate: bool,
    overflow: bool,
    modes: InputModes,
}

impl Default for ModeScanner {
    fn default() -> Self {
        Self {
            state: State::Ground,
            prefix: 0,
            params: Vec::new(),
            intermediate: false,
            overflow: false,
            modes: InputModes::default(),
        }
    }
}

impl ModeScanner {
    pub(crate) fn modes(&self) -> InputModes {
        self.modes
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.step(byte);
        }
    }

    fn step(&mut self, byte: u8) {
        match self.state {
            State::Ground => {
                if byte == 0x1b {
                    self.state = State::Escape;
                }
            }
            State::Escape => self.escape(byte),
            State::Csi => match byte {
                0x1b => self.state = State::Escape,
                0x18 | 0x1a => self.state = State::Ground,
                0x30..=0x3b => self.push_param(byte),
                0x3c..=0x3f if self.params.is_empty() && self.prefix == 0 && !self.intermediate => {
                    self.prefix = byte;
                }
                0x3c..=0x3f => self.overflow = true,
                0x20..=0x2f => self.intermediate = true,
                0x40..=0x7e => {
                    if !self.overflow && !self.intermediate {
                        self.dispatch(byte);
                    }
                    self.state = State::Ground;
                }
                _ => {}
            },
            State::String => match byte {
                0x07 => self.state = State::Ground,
                0x1b => self.state = State::StringEscape,
                0x18 | 0x1a => self.state = State::Ground,
                _ => {}
            },
            State::StringEscape => {
                if byte == b'\\' {
                    self.state = State::Ground;
                } else {
                    self.escape(byte);
                }
            }
        }
    }

    fn escape(&mut self, byte: u8) {
        self.state = match byte {
            b'[' => {
                self.prefix = 0;
                self.params.clear();
                self.intermediate = false;
                self.overflow = false;
                State::Csi
            }
            b']' | b'P' | b'_' | b'^' | b'X' => State::String,
            b'c' => {
                self.modes = InputModes::default();
                State::Ground
            }
            0x1b => State::Escape,
            _ => State::Ground,
        };
    }

    fn push_param(&mut self, byte: u8) {
        if self.params.len() >= MAX_PARAMS {
            self.overflow = true;
        } else {
            self.params.push(byte);
        }
    }

    fn numbers(&self) -> Vec<Option<u32>> {
        self.params
            .split(|b| *b == b';')
            .map(|p| {
                let main = p.split(|b| *b == b':').next().unwrap_or(&[]);
                if main.is_empty() {
                    None
                } else {
                    std::str::from_utf8(main).ok().and_then(|s| s.parse::<u32>().ok())
                }
            })
            .collect()
    }

    fn dispatch(&mut self, final_byte: u8) {
        let numbers = self.numbers();
        let first = numbers.first().copied().flatten();
        let modes = &mut self.modes;
        match (self.prefix, final_byte) {
            (b'?', b'h') | (b'?', b'l') => {
                let on = final_byte == b'h';
                for mode in numbers.iter().flatten() {
                    if let Some(bit) = TRACKED.iter().position(|m| u32::from(*m) == *mode) {
                        if on {
                            modes.dec |= 1 << bit;
                        } else {
                            modes.dec &= !(1 << bit);
                        }
                    } else if matches!(mode, 47 | 1047 | 1049) {
                        modes.alternate = on;
                    }
                }
            }
            (b'>', b'u') => {
                let s = modes.screen();
                modes.kitty_depth[s] = modes.kitty_depth[s].saturating_add(1);
            }
            (b'<', b'u') => {
                let s = modes.screen();
                let count = first.unwrap_or(1).max(1);
                let count = u8::try_from(count).unwrap_or(u8::MAX);
                modes.kitty_depth[s] = modes.kitty_depth[s].saturating_sub(count);
            }
            (b'=', b'u') => {
                let s = modes.screen();
                if modes.kitty_depth[s] == 0 {
                    let flags = first.unwrap_or(0);
                    let how = numbers.get(1).copied().flatten().unwrap_or(1);
                    modes.kitty_base[s] = match how {
                        2 => modes.kitty_base[s] | flags,
                        3 => modes.kitty_base[s] & !flags,
                        _ => flags,
                    };
                }
            }
            (b'>', b'm') => {
                if first.map_or(true, |resource| resource == 4) {
                    let level = numbers.get(1).copied().flatten().unwrap_or(0);
                    modes.modify_other_keys = u8::try_from(level).unwrap_or(u8::MAX);
                }
            }
            (b'>', b'n') => {
                if first == Some(4) {
                    modes.modify_other_keys = 0;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(bytes: &[u8]) -> InputModes {
        let mut scanner = ModeScanner::default();
        scanner.feed(bytes);
        scanner.modes()
    }

    /// The modes a terminal is in once it has read the reset as well.
    fn after_reset(scanner: &mut ModeScanner, baseline: &InputModes) -> InputModes {
        let reset = scanner.modes().reset_to(baseline);
        scanner.feed(&reset);
        scanner.modes()
    }

    #[test]
    fn mouse_focus_and_theme_left_on_are_switched_off() {
        let baseline = InputModes::default();
        let mut scanner = ModeScanner::default();
        scanner.feed(b"\x1b[?1004h\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?2031h\x1b[?1049l");
        assert_eq!(scanner.modes().reset_to(&baseline), b"\x1b[?1000;1002;1003;1004;1006;2031l".to_vec());
        assert_eq!(after_reset(&mut scanner, &baseline), baseline);
    }

    #[test]
    fn modes_the_shell_already_had_are_left_alone() {
        let mut scanner = ModeScanner::default();
        scanner.feed(b"\x1b[?9001h\x1b[?1004h");
        let baseline = scanner.modes();
        scanner.feed(b"\x1b[?1003;1006h");
        assert_eq!(scanner.modes().reset_to(&baseline), b"\x1b[?1003;1006l".to_vec());
        assert_eq!(after_reset(&mut scanner, &baseline), baseline);
    }

    #[test]
    fn a_program_that_cleaned_up_needs_nothing() {
        let modes = scan(b"\x1b[?1003;1006h\x1b[>1u\x1b[>4;2m\x1b[?1003;1006l\x1b[<u\x1b[>4m");
        assert!(modes.reset_to(&InputModes::default()).is_empty());
    }

    #[test]
    fn kitty_entries_pushed_by_the_program_are_popped() {
        let mut scanner = ModeScanner::default();
        scanner.feed(b"\x1b[>5u");
        let baseline = scanner.modes();
        scanner.feed(b"\x1b[>1u\x1b[>3u");
        assert_eq!(scanner.modes().reset_to(&baseline), b"\x1b[<2u".to_vec());
        assert_eq!(after_reset(&mut scanner, &baseline), baseline);
    }

    #[test]
    fn kitty_stacks_are_per_screen() {
        let mut scanner = ModeScanner::default();
        scanner.feed(b"\x1b[>1u");
        let baseline = scanner.modes();
        scanner.feed(b"\x1b[?1049h\x1b[>1u\x1b[>1u\x1b[?1049l");
        assert!(scanner.modes().reset_to(&baseline).is_empty());
        scanner.feed(b"\x1b[?1049h");
        assert_eq!(scanner.modes().reset_to(&baseline), b"\x1b[<2u".to_vec());
    }

    #[test]
    fn kitty_flags_set_on_an_empty_stack_are_restored() {
        let mut scanner = ModeScanner::default();
        scanner.feed(b"\x1b[=11;1u\x1b[=4;2u");
        assert_eq!(scanner.modes().reset_to(&InputModes::default()), b"\x1b[=0;1u".to_vec());
        assert_eq!(after_reset(&mut scanner, &InputModes::default()), InputModes::default());
    }

    #[test]
    fn modify_other_keys_returns_to_the_baseline_level() {
        let mut scanner = ModeScanner::default();
        scanner.feed(b"\x1b[>4;1m");
        let baseline = scanner.modes();
        scanner.feed(b"\x1b[>4;2m");
        assert_eq!(scanner.modes().reset_to(&baseline), b"\x1b[>4;1m".to_vec());
        assert_eq!(after_reset(&mut scanner, &baseline), baseline);
        assert_eq!(scan(b"\x1b[>4;2m").reset_to(&InputModes::default()), b"\x1b[>4m".to_vec());
        assert!(scan(b"\x1b[>4;2m\x1b[>4n").reset_to(&InputModes::default()).is_empty());
    }

    #[test]
    fn sequences_split_across_reads_are_followed() {
        let input: &[u8] = b"\x1b[?1003;1006h\x1b[>1u";
        for cut in 0..input.len() {
            let mut scanner = ModeScanner::default();
            scanner.feed(&input[..cut]);
            scanner.feed(&input[cut..]);
            assert_eq!(scanner.modes(), scan(input), "cut at {}", cut);
        }
    }

    #[test]
    fn strings_and_foreign_sequences_are_not_read_as_mode_switches() {
        let modes = scan(b"\x1b]0;[?1003h\x07\x1bP[?1000h\x1b\\\x1b[1;2?1003h\x1b[?1003$p\x1b[?1003\x18h");
        assert_eq!(modes, InputModes::default());
    }

    #[test]
    fn an_escape_inside_a_string_starts_a_sequence_as_terminals_do() {
        assert_eq!(scan(b"\x1b]0;title\x1b[?1003h"), scan(b"\x1b[?1003h"));
    }

    #[test]
    fn full_reset_clears_everything() {
        let modes = scan(b"\x1b[?1003;1006;2031h\x1b[>1u\x1b[>4;2m\x1bc");
        assert_eq!(modes, InputModes::default());
    }
}
