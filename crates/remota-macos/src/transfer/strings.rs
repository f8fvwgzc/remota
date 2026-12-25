//! Text conversions that survive any input.
//!
//! `NSString::from_str` and `CFString::from_str` drop a leading byte order mark, which would let
//! `<mark>..` pass for a safe name and then become `..`. `NSString::to_string` reads a null pointer
//! when another app supplies half a surrogate pair.

use std::ptr::NonNull;

use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_core_foundation::CFString;
use objc2_foundation::NSString;

/// Keeps every character, including a byte order mark.
pub fn ns_string(text: &str) -> Retained<NSString> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let start = NonNull::from(units.as_slice()).cast();
    // SAFETY: `start` points to `units.len()` UTF-16 units, which are copied.
    unsafe { NSString::initWithCharacters_length(NSString::alloc(), start, units.len()) }
}

/// Replaces what is not valid Unicode.
pub fn rust_string(text: &NSString) -> String {
    AsRef::<CFString>::as_ref(text).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_character_survives() {
        for text in [
            "",
            "a",
            "\u{feff}..",
            "\u{feff}",
            "a\0b",
            "测试 😀 e\u{301}",
            &"é😀".repeat(100),
        ] {
            assert_eq!(rust_string(&ns_string(text)), text, "{text:?}");
        }
    }

    #[test]
    fn half_a_surrogate_pair_is_replaced() {
        let units: [u16; 3] = [0x61, 0xD83D, 0x62];
        let units_ptr = NonNull::from(&units).cast();
        // SAFETY: the pointer is to that many UTF-16 units, which are copied.
        let text = unsafe {
            NSString::initWithCharacters_length(NSString::alloc(), units_ptr, units.len())
        };
        assert_eq!(rust_string(&text), "a\u{fffd}b");
    }
}
