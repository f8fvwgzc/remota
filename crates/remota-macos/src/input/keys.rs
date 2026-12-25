//! DOM key codes, hardware key codes and the flags macOS expects on each key.

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::LazyLock;

use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventSource, CGEventSourceStateID};

pub type KeyCode = u16;
/// Hardware keys that type each printable ASCII character on some keyboard layout.
pub type LayoutMap = HashMap<u8, KeyStroke>;

pub const FN_KEY: KeyCode = 0x3F;
pub const MODIFIER_KEYS: RangeInclusive<KeyCode> = 0x36..=0x3F;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    pub key: KeyCode,
    pub flags: CGEventFlags,
}

impl KeyStroke {
    const fn plain(key: KeyCode) -> Self {
        Self {
            key,
            flags: CGEventFlags::empty(),
        }
    }
}

/// `KeyboardEvent.code` names in key code order; `|` separates names that share a key.
const DOM_CODES: &str = "\
    KeyA,KeyS,KeyD,KeyF,KeyH,KeyG,KeyZ,KeyX,KeyC,KeyV,IntlBackslash,KeyB,KeyQ,KeyW,KeyE,KeyR,KeyY,KeyT,\
    Digit1,Digit2,Digit3,Digit4,Digit6,Digit5,Equal,Digit9,Digit7,Minus,Digit8,Digit0,BracketRight,KeyO,\
    KeyU,BracketLeft,KeyI,KeyP,Enter,KeyL,KeyJ,Quote,KeyK,Semicolon,Backslash|IntlHash,Comma,Slash,KeyN,KeyM,Period,\
    Tab,Space,Backquote,Backspace,,Escape,MetaRight,MetaLeft,ShiftLeft,CapsLock,AltLeft,ControlLeft,\
    ShiftRight,AltRight,ControlRight,Fn,F17,NumpadDecimal,,NumpadMultiply,,NumpadAdd,,NumLock,\
    AudioVolumeUp,AudioVolumeDown,AudioVolumeMute,NumpadDivide,NumpadEnter,,NumpadSubtract,F18,F19,\
    NumpadEqual,Numpad0,Numpad1,Numpad2,Numpad3,Numpad4,Numpad5,Numpad6,Numpad7,F20,Numpad8,Numpad9,\
    IntlYen,IntlRo,NumpadComma,F5,F6,F7,F3,F8,F9,Lang2,F11,Lang1,F13,F16,F14,,F10,ContextMenu,F12,,F15,\
    Insert|Help,Home,PageUp,Delete,F4,End,F2,PageDown,F1,ArrowLeft,ArrowRight,ArrowDown,ArrowUp";

static KEY_CODES: LazyLock<HashMap<&'static str, KeyCode>> = LazyLock::new(|| {
    (0..)
        .zip(DOM_CODES.split(','))
        .flat_map(|(key, names)| names.split('|').map(move |name| (name, key)))
        .filter(|(name, _)| !name.is_empty())
        .collect()
});

/// Numeric pad, Help and Fn bits macOS puts on a key itself, whatever modifiers are held.
static CLASSIFICATION: LazyLock<HashMap<KeyCode, CGEventFlags>> = LazyLock::new(|| {
    let native =
        CGEventFlags::MaskNumericPad | CGEventFlags::MaskHelp | CGEventFlags::MaskSecondaryFn;
    let source = CGEventSource::new(CGEventSourceStateID::Private);
    KEY_CODES
        .values()
        .filter(|key| !MODIFIER_KEYS.contains(key))
        .filter_map(|&key| {
            let event = CGEvent::new_keyboard_event(source.as_deref(), key, true)?;
            let flags = CGEvent::flags(Some(&event)) & native;
            (!flags.is_empty()).then_some((key, flags))
        })
        .collect()
});

/// Key code for a `KeyboardEvent.code` name.
pub fn key_code(name: &str) -> Option<KeyCode> {
    KEY_CODES.get(name).copied()
}

pub fn classification_flags(key: KeyCode) -> CGEventFlags {
    CLASSIFICATION
        .get(&key)
        .copied()
        .unwrap_or(CGEventFlags::empty())
}

/// Flags for the modifier bits the viewer sends. Bits it does not define are ignored.
pub fn modifier_flags(bits: u8) -> CGEventFlags {
    [
        CGEventFlags::MaskShift,
        CGEventFlags::MaskControl,
        CGEventFlags::MaskAlternate,
        CGEventFlags::MaskCommand,
        CGEventFlags::MaskAlphaShift,
    ]
    .into_iter()
    .enumerate()
    .filter(|(bit, _)| bits & (1 << bit) != 0)
    .fold(CGEventFlags::empty(), |flags, (_, flag)| flags | flag)
}

/// The key that types a grapheme cluster, for Return, Tab and printable ASCII. `layout` wins over
/// the US ANSI layout, which fills its gaps.
pub fn text_key_stroke(cluster: &str, layout: &LayoutMap) -> Option<KeyStroke> {
    match *cluster.as_bytes() {
        [b'\n' | b'\r'] | [b'\r', b'\n'] => Some(KeyStroke::plain(0x24)),
        [b'\t'] => Some(KeyStroke::plain(0x30)),
        [byte @ 0x20..=0x7E] => layout.get(&byte).copied().or_else(|| us_ansi_stroke(byte)),
        _ => None,
    }
}

/// Key code, then what the key types without and with Shift.
const US_ANSI: [(KeyCode, &[u8]); 48] = [
    (0x00, b"aA"),
    (0x01, b"sS"),
    (0x02, b"dD"),
    (0x03, b"fF"),
    (0x04, b"hH"),
    (0x05, b"gG"),
    (0x06, b"zZ"),
    (0x07, b"xX"),
    (0x08, b"cC"),
    (0x09, b"vV"),
    (0x0B, b"bB"),
    (0x0C, b"qQ"),
    (0x0D, b"wW"),
    (0x0E, b"eE"),
    (0x0F, b"rR"),
    (0x10, b"yY"),
    (0x11, b"tT"),
    (0x12, b"1!"),
    (0x13, b"2@"),
    (0x14, b"3#"),
    (0x15, b"4$"),
    (0x16, b"6^"),
    (0x17, b"5%"),
    (0x18, b"=+"),
    (0x19, b"9("),
    (0x1A, b"7&"),
    (0x1B, b"-_"),
    (0x1C, b"8*"),
    (0x1D, b"0)"),
    (0x1E, b"]}"),
    (0x1F, b"oO"),
    (0x20, b"uU"),
    (0x21, b"[{"),
    (0x22, b"iI"),
    (0x23, b"pP"),
    (0x25, b"lL"),
    (0x26, b"jJ"),
    (0x27, b"'\""),
    (0x28, b"kK"),
    (0x29, b";:"),
    (0x2A, b"\\|"),
    (0x2B, b",<"),
    (0x2C, b"/?"),
    (0x2D, b"nN"),
    (0x2E, b"mM"),
    (0x2F, b".>"),
    (0x31, b" "),
    (0x32, b"`~"),
];

fn us_ansi_stroke(byte: u8) -> Option<KeyStroke> {
    US_ANSI.iter().find_map(|&(key, typed)| {
        let shifted = typed.iter().position(|&b| b == byte)? == 1;
        let flags = if shifted {
            CGEventFlags::MaskShift
        } else {
            CGEventFlags::empty()
        };
        Some(KeyStroke { key, flags })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn us(text: &str) -> Option<KeyStroke> {
        text_key_stroke(text, &LayoutMap::new())
    }

    fn shifted(key: KeyCode) -> KeyStroke {
        KeyStroke {
            key,
            flags: CGEventFlags::MaskShift,
        }
    }

    #[test]
    fn us_ansi_covers_all_printable_ascii() {
        for byte in 0x20..=0x7E_u8 {
            assert!(us(&char::from(byte).to_string()).is_some(), "0x{byte:x}");
        }
        assert_eq!(us("a"), Some(KeyStroke::plain(0x00)));
        assert_eq!(us("A"), Some(shifted(0x00)));
        assert_eq!(us("@"), Some(shifted(0x13)));
        assert_eq!(us("\n"), Some(KeyStroke::plain(0x24)));
        assert_eq!(us("\r\n"), Some(KeyStroke::plain(0x24)));
        assert_eq!(us("\t"), Some(KeyStroke::plain(0x30)));
        for other in ["\u{7}", "é", "中", "a\u{301}"] {
            assert_eq!(us(other), None, "{other:?}");
        }
    }

    #[test]
    fn layout_overrides_us_ansi() {
        let azerty = LayoutMap::from([
            (b'a', KeyStroke::plain(0x0C)),
            (b'q', KeyStroke::plain(0x00)),
        ]);
        assert_eq!(text_key_stroke("a", &azerty), Some(KeyStroke::plain(0x0C)));
        assert_eq!(text_key_stroke("q", &azerty), Some(KeyStroke::plain(0x00)));
        assert_eq!(text_key_stroke("b", &azerty), Some(KeyStroke::plain(0x0B)));
    }

    #[test]
    fn dom_codes_line_up_with_key_codes() {
        for (name, key) in [
            ("KeyA", 0x00),
            ("Enter", 0x24),
            ("Backslash", 0x2A),
            ("IntlHash", 0x2A),
            ("Escape", 0x35),
            ("MetaRight", 0x36),
            ("Fn", FN_KEY),
            ("Numpad0", 0x52),
            ("ContextMenu", 0x6E),
            ("Insert", 0x72),
            ("Help", 0x72),
            ("ArrowUp", 0x7E),
        ] {
            assert_eq!(key_code(name), Some(key), "{name}");
        }
        assert_eq!(key_code(""), None);
        assert_eq!(key_code("Power"), None);
    }

    #[test]
    fn modifier_bits() {
        assert_eq!(modifier_flags(0xE0), CGEventFlags::empty());
        assert_eq!(
            modifier_flags(0b1_1001),
            CGEventFlags::MaskShift | CGEventFlags::MaskCommand | CGEventFlags::MaskAlphaShift
        );
    }
}
