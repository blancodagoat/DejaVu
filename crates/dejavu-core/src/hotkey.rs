//! Global hotkey binding: a non-modifier key plus any of Ctrl/Alt/Shift/Win.
//! Round-trips through the same strings 1.4 writes to config.json ("Alt+F10", "PrintScreen").

use std::borrow::Cow;
use std::fmt;
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HotkeyBinding {
    pub key: u32,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

impl HotkeyBinding {
    pub const DEFAULT_SAVE: HotkeyBinding = HotkeyBinding {
        key: 0x79,
        ctrl: false,
        alt: true,
        shift: false,
        win: false,
    };

    /// Alt+F11, next to the save hotkey. ShadowPlay's Alt+F1 and PrintScreen are left
    /// alone: other tools on a gaming PC hold them.
    pub const DEFAULT_SCREENSHOT: HotkeyBinding = HotkeyBinding {
        key: 0x7A,
        ctrl: false,
        alt: true,
        shift: false,
        win: false,
    };

    /// Win32 fsModifiers, including MOD_NOREPEAT so a held key fires once.
    pub fn modifiers(&self) -> u32 {
        let mut m = 0x4000;
        if self.ctrl {
            m |= 0x2;
        }
        if self.alt {
            m |= 0x1;
        }
        if self.shift {
            m |= 0x4;
        }
        if self.win {
            m |= 0x8;
        }
        m
    }

    pub fn is_valid(&self) -> bool {
        self.key != 0 && !Self::is_modifier(self.key)
    }

    pub fn is_modifier(vk: u32) -> bool {
        matches!(vk, 0x10 | 0x11 | 0x12 | 0xA0..=0xA5 | 0x5B | 0x5C)
    }

    pub fn parse(text: &str) -> Option<HotkeyBinding> {
        let mut b = HotkeyBinding {
            key: 0,
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
        };
        for raw in text.split('+').map(str::trim).filter(|p| !p.is_empty()) {
            match raw.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => b.ctrl = true,
                "alt" => b.alt = true,
                "shift" => b.shift = true,
                "win" | "windows" => b.win = true,
                _ => b.key = parse_key(raw)?,
            }
        }
        b.is_valid().then_some(b)
    }
}

impl fmt::Display for HotkeyBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (on, word) in [
            (self.ctrl, "Ctrl+"),
            (self.alt, "Alt+"),
            (self.shift, "Shift+"),
            (self.win, "Win+"),
        ] {
            if on {
                f.write_str(word)?;
            }
        }
        match key_name(self.key) {
            Some(name) => f.write_str(name),
            None => write!(f, "{}", self.key),
        }
    }
}

/// Display names that differ from the Keys enum name (KeyName in HotkeyBinding.cs).
const OVERRIDES: &[(u32, &str)] = &[
    (0x2C, "PrintScreen"),
    (0x0D, "Enter"),
    (0x14, "CapsLock"),
    (0x22, "PageDown"),
    (0x21, "PageUp"),
    (0x08, "Backspace"),
    (0x1B, "Esc"),
    (0xBD, "-"),
    (0xBB, "="),
    (0xDB, "["),
    (0xDD, "]"),
    (0xBA, ";"),
    (0xDE, "'"),
    (0xBC, ","),
    (0xBE, "."),
    (0xBF, "/"),
    (0xDC, "\\"),
    (0xC0, "`"),
    (0x30, "0"),
    (0x31, "1"),
    (0x32, "2"),
    (0x33, "3"),
    (0x34, "4"),
    (0x35, "5"),
    (0x36, "6"),
    (0x37, "7"),
    (0x38, "8"),
    (0x39, "9"),
];

/// Parse-only aliases (TryParseKey in HotkeyBinding.cs), matched lowercase.
const ALIASES: &[(&str, u32)] = &[
    ("printscreen", 0x2C),
    ("prtsc", 0x2C),
    ("snapshot", 0x2C),
    ("enter", 0x0D),
    ("return", 0x0D),
    ("capslock", 0x14),
    ("pagedown", 0x22),
    ("pageup", 0x21),
    ("backspace", 0x08),
    ("esc", 0x1B),
    ("escape", 0x1B),
    ("-", 0xBD),
    ("=", 0xBB),
    ("[", 0xDB),
    ("]", 0xDD),
    (";", 0xBA),
    ("'", 0xDE),
    (",", 0xBC),
    (".", 0xBE),
    ("/", 0xBF),
    ("\\", 0xDC),
    ("`", 0xC0),
];

/// System.Windows.Forms.Keys names, minus the ranges generated in `keys_table`.
/// For duplicate values the first entry is the one written.
const NAMED: &[(&str, u32)] = &[
    ("LButton", 1),
    ("RButton", 2),
    ("Cancel", 3),
    ("MButton", 4),
    ("XButton1", 5),
    ("XButton2", 6),
    ("Back", 8),
    ("Tab", 9),
    ("LineFeed", 0x0A),
    ("Clear", 0x0C),
    ("Return", 0x0D),
    ("Enter", 0x0D),
    ("ShiftKey", 0x10),
    ("ControlKey", 0x11),
    ("Menu", 0x12),
    ("Pause", 0x13),
    ("Capital", 0x14),
    ("CapsLock", 0x14),
    ("KanaMode", 0x15),
    ("HangulMode", 0x15),
    ("HanguelMode", 0x15),
    ("JunjaMode", 0x17),
    ("FinalMode", 0x18),
    ("HanjaMode", 0x19),
    ("KanjiMode", 0x19),
    ("Escape", 0x1B),
    ("IMEConvert", 0x1C),
    ("IMENonconvert", 0x1D),
    ("IMEAccept", 0x1E),
    ("IMEAceept", 0x1E),
    ("IMEModeChange", 0x1F),
    ("Space", 0x20),
    ("Prior", 0x21),
    ("PageUp", 0x21),
    ("Next", 0x22),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Left", 0x25),
    ("Up", 0x26),
    ("Right", 0x27),
    ("Down", 0x28),
    ("Select", 0x29),
    ("Print", 0x2A),
    ("Execute", 0x2B),
    ("Snapshot", 0x2C),
    ("PrintScreen", 0x2C),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("Help", 0x2F),
    ("LWin", 0x5B),
    ("RWin", 0x5C),
    ("Apps", 0x5D),
    ("Sleep", 0x5F),
    ("Multiply", 0x6A),
    ("Add", 0x6B),
    ("Separator", 0x6C),
    ("Subtract", 0x6D),
    ("Decimal", 0x6E),
    ("Divide", 0x6F),
    ("NumLock", 0x90),
    ("Scroll", 0x91),
    ("LShiftKey", 0xA0),
    ("RShiftKey", 0xA1),
    ("LControlKey", 0xA2),
    ("RControlKey", 0xA3),
    ("LMenu", 0xA4),
    ("RMenu", 0xA5),
    ("BrowserBack", 0xA6),
    ("BrowserForward", 0xA7),
    ("BrowserRefresh", 0xA8),
    ("BrowserStop", 0xA9),
    ("BrowserSearch", 0xAA),
    ("BrowserFavorites", 0xAB),
    ("BrowserHome", 0xAC),
    ("VolumeMute", 0xAD),
    ("VolumeDown", 0xAE),
    ("VolumeUp", 0xAF),
    ("MediaNextTrack", 0xB0),
    ("MediaPreviousTrack", 0xB1),
    ("MediaStop", 0xB2),
    ("MediaPlayPause", 0xB3),
    ("LaunchMail", 0xB4),
    ("SelectMedia", 0xB5),
    ("LaunchApplication1", 0xB6),
    ("LaunchApplication2", 0xB7),
    ("OemSemicolon", 0xBA),
    ("Oem1", 0xBA),
    ("Oemplus", 0xBB),
    ("Oemcomma", 0xBC),
    ("OemMinus", 0xBD),
    ("OemPeriod", 0xBE),
    ("OemQuestion", 0xBF),
    ("Oem2", 0xBF),
    ("Oemtilde", 0xC0),
    ("Oem3", 0xC0),
    ("OemOpenBrackets", 0xDB),
    ("Oem4", 0xDB),
    ("OemPipe", 0xDC),
    ("Oem5", 0xDC),
    ("OemCloseBrackets", 0xDD),
    ("Oem6", 0xDD),
    ("OemQuotes", 0xDE),
    ("Oem7", 0xDE),
    ("Oem8", 0xDF),
    ("OemBackslash", 0xE2),
    ("Oem102", 0xE2),
    ("ProcessKey", 0xE5),
    ("Packet", 0xE7),
    ("Attn", 0xF6),
    ("Crsel", 0xF7),
    ("Exsel", 0xF8),
    ("EraseEof", 0xF9),
    ("Play", 0xFA),
    ("Zoom", 0xFB),
    ("NoName", 0xFC),
    ("Pa1", 0xFD),
    ("OemClear", 0xFE),
];

/// The full Keys name table: NAMED plus D0-D9, A-Z, NumPad0-9 and F1-F24.
fn keys_table() -> &'static [(Cow<'static, str>, u32)] {
    static TABLE: OnceLock<Vec<(Cow<'static, str>, u32)>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t: Vec<(Cow<'static, str>, u32)> =
            NAMED.iter().map(|&(n, v)| (Cow::Borrowed(n), v)).collect();
        t.extend((0..10).map(|i| (Cow::Owned(format!("D{i}")), 0x30 + i)));
        t.extend((0..26u8).map(|i| {
            (
                Cow::Owned(char::from(b'A' + i).to_string()),
                0x41 + u32::from(i),
            )
        }));
        t.extend((0..10).map(|i| (Cow::Owned(format!("NumPad{i}")), 0x60 + i)));
        t.extend((1..=24).map(|i| (Cow::Owned(format!("F{i}")), 0x6F + i)));
        t
    })
}

fn key_name(vk: u32) -> Option<&'static str> {
    OVERRIDES
        .iter()
        .find(|&&(v, _)| v == vk)
        .map(|&(_, n)| n)
        .or_else(|| {
            keys_table()
                .iter()
                .find(|(_, v)| *v == vk)
                .map(|(n, _)| n.as_ref())
        })
}

/// Enum.TryParse for one element: a Keys name (case-insensitive) or a decimal integer.
fn enum_value(s: &str) -> Option<u32> {
    let s = s.trim();
    keys_table()
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(s))
        .map(|&(_, v)| v)
        .or_else(|| s.parse::<i32>().ok().map(|v| v as u32))
}

fn parse_key(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    if let Some(&(_, v)) = ALIASES.iter().find(|&&(a, _)| a == lower) {
        return Some(v);
    }
    if let &[d @ b'0'..=b'9'] = name.as_bytes() {
        return Some(0x30 + u32::from(d - b'0'));
    }
    // Enum.TryParse also ORs a comma-separated list of names/values. As in 1.4, list
    // elements do not see the aliases above ("A,1" is A | LButton, not A | D1).
    name.split(',')
        .try_fold(0, |acc, part| Some(acc | enum_value(part)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    const DEFAULT_SAVE: HotkeyBinding = HotkeyBinding::DEFAULT_SAVE;
    fn parse(s: &str) -> Option<HotkeyBinding> {
        HotkeyBinding::parse(s)
    }
    fn valid_binding(vk: u32) -> Option<HotkeyBinding> {
        let b = HotkeyBinding {
            key: vk,
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
        };
        b.is_valid().then_some(b)
    }

    #[test]
    fn hotkey_ported_from_tests_cs() {
        assert_eq!(DEFAULT_SAVE.to_string(), "Alt+F10");
        assert_eq!(parse("Alt+F10"), Some(DEFAULT_SAVE));
        assert_eq!(parse(" alt + f10 "), Some(DEFAULT_SAVE));
        assert_eq!(parse("Ctrl+Shift"), None);
    }

    #[test]
    fn hotkey_round_trips_every_vk() {
        // vk 7 has no name, prints "7", which parses as the digit 0x37 (same in 1.4)
        for vk in (1..=0xFE).filter(|&v| v != 7) {
            if let Some(b) = valid_binding(vk) {
                assert_eq!(parse(&b.to_string()), Some(b), "vk {vk:#X} -> {b}");
            }
        }
    }

    #[test]
    fn hotkey_edge_cases() {
        assert_eq!(parse("prtsc").unwrap().key, 0x2C);
        assert_eq!(parse("snapshot").unwrap().key, 0x2C);
        assert_eq!(parse("control+return").unwrap().to_string(), "Ctrl+Enter");
        assert_eq!(parse("windows+escape").unwrap().to_string(), "Win+Esc");
        assert_eq!(parse("121").unwrap().key, 0x79);
        assert_eq!(parse("Next").unwrap().key, 0x22);
        assert_eq!(parse("Capital").unwrap().to_string(), "CapsLock");
        assert_eq!(parse("A+B").unwrap().key, 0x42);
        assert_eq!(
            parse("Win+Shift+Alt+Ctrl+K").unwrap().to_string(),
            "Ctrl+Alt+Shift+Win+K"
        );
        for s in ["Ctrl+", "", "   ", "LWin", "Ctrl+Bogus"] {
            assert_eq!(parse(s), None, "{s:?}");
        }
        assert_eq!(DEFAULT_SAVE.modifiers() & 0x4000, 0x4000);
    }

    #[test]
    fn hotkey_enum_parse_quirks() {
        // Enum.TryParse: comma lists OR together; first listed duplicate name is written.
        assert_eq!(parse("A, B").unwrap().key, 0x43);
        assert_eq!(parse("A,,B"), None);
        assert_eq!(parse("Oem1").unwrap().to_string(), ";");
        assert_eq!(parse("hangulmode").unwrap().to_string(), "KanaMode");
        assert_eq!(parse("Ctrl+F01"), None);
        assert_eq!(parse("Ctrl+7").unwrap().key, 0x37);
        assert_eq!(parse("Shift+14").unwrap().to_string(), "Shift+14");
        assert_eq!(DEFAULT_SAVE.modifiers(), 0x4001);
    }

    #[test]
    fn numpad_keys_parse_format_and_round_trip() {
        let keys = [
            ("NumPad0", 0x60),
            ("NumPad1", 0x61),
            ("NumPad2", 0x62),
            ("NumPad3", 0x63),
            ("NumPad4", 0x64),
            ("NumPad5", 0x65),
            ("NumPad6", 0x66),
            ("NumPad7", 0x67),
            ("NumPad8", 0x68),
            ("NumPad9", 0x69),
            ("Multiply", 0x6A),
            ("Add", 0x6B),
            ("Subtract", 0x6D),
            ("Decimal", 0x6E),
            ("Divide", 0x6F),
        ];
        for (name, vk) in keys {
            let bare = parse(name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(bare.key, vk, "{name}");
            assert_eq!(bare.to_string(), name);
            assert_eq!(parse(&name.to_ascii_lowercase()), Some(bare), "{name}");
            let combo = format!("Ctrl+Alt+{name}");
            let b = parse(&combo).unwrap_or_else(|| panic!("{combo}"));
            assert_eq!((b.key, b.ctrl, b.alt, b.shift), (vk, true, true, false));
            assert_eq!(b.to_string(), combo);
            assert_eq!(parse(&b.to_string()), Some(b));
        }
    }

    #[test]
    fn default_screenshot_is_alt_f11() {
        let d = HotkeyBinding::DEFAULT_SCREENSHOT;
        assert_eq!(d.to_string(), "Alt+F11");
        assert_eq!(parse("Alt+F11"), Some(d));
        assert_ne!(d, DEFAULT_SAVE);
    }
}
