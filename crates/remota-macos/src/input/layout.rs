//! Reads the user's keyboard layout, so typed text uses the keys that produce it on this Mac.

use std::ffi::c_ulong;
use std::ptr::NonNull;
use std::sync::Arc;

use objc2::MainThreadMarker;
use objc2_core_foundation::{CFData, CFRetained, CFString, CFType};
use objc2_core_graphics::CGEventFlags;
use parking_lot::Mutex;

use super::keys::{KeyCode, KeyStroke, LayoutMap};

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C-unwind" {
    static kTISPropertyInputSourceID: &'static CFString;
    static kTISPropertyUnicodeKeyLayoutData: &'static CFString;

    fn TISCopyCurrentKeyboardLayoutInputSource() -> Option<NonNull<CFType>>;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> Option<NonNull<CFType>>;
    fn TISGetInputSourceProperty(source: &CFType, key: &CFString) -> Option<NonNull<CFType>>;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const u8,
        virtual_key: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        options: u32,
        dead_key_state: *mut u32,
        max_length: c_ulong,
        actual_length: *mut c_ulong,
        characters: *mut u16,
    ) -> i32;
}

const KEY_ACTION_DOWN: u16 = 0;
/// The original passes `kUCKeyTranslateNoDeadKeysBit` (0) where the mask (1) was meant. That is
/// what makes dead keys report a dead-key state, which is how they are skipped below.
const TRANSLATE_OPTIONS: u32 = 0;
const PRINTABLE_ASCII: usize = 95;

/// Every key that can type text, in the order the layout is searched.
fn text_keys() -> impl Iterator<Item = KeyCode> {
    // Without Return (0x24), Tab (0x30) and the modifier, keypad and function keys.
    (0x00..=0x23)
        .chain(0x25..=0x2F)
        .chain([0x31, 0x32, 0x5D, 0x5E])
}

/// `modifierKeyState` of `UCKeyTranslate`, and the event flags for it, in order of preference.
const MODIFIER_LEVELS: [(u32, CGEventFlags); 4] = [
    (0, CGEventFlags::empty()),
    (2, CGEventFlags::MaskShift),
    (8, CGEventFlags::MaskAlternate),
    (
        2 | 8,
        CGEventFlags::MaskShift.union(CGEventFlags::MaskAlternate),
    ),
];

struct InputSource(CFRetained<CFType>);

impl InputSource {
    fn current(_: MainThreadMarker) -> Option<Self> {
        // SAFETY: called on the main thread, and a Copy function returns an owned reference.
        unsafe { TISCopyCurrentKeyboardLayoutInputSource().map(|s| Self(CFRetained::from_raw(s))) }
    }

    fn ascii_capable(_: MainThreadMarker) -> Option<Self> {
        // SAFETY: called on the main thread, and a Copy function returns an owned reference.
        unsafe {
            TISCopyCurrentASCIICapableKeyboardLayoutInputSource()
                .map(|s| Self(CFRetained::from_raw(s)))
        }
    }

    fn property(&self, key: &CFString) -> Option<CFRetained<CFType>> {
        // SAFETY: the value is borrowed from the source, which is alive, so it can be retained.
        unsafe { TISGetInputSourceProperty(&self.0, key).map(|v| CFRetained::retain(v)) }
    }

    fn id(&self) -> String {
        // SAFETY: a constant of the framework.
        let key = unsafe { kTISPropertyInputSourceID };
        self.property(key)
            .and_then(|id| id.downcast::<CFString>().ok())
            .map(|id| id.to_string())
            .unwrap_or_default()
    }

    /// Adds the ASCII characters this layout types that `map` does not have yet.
    fn merge_into(&self, map: &mut LayoutMap) {
        // SAFETY: a constant of the framework.
        let key = unsafe { kTISPropertyUnicodeKeyLayoutData };
        let Some(data) = self
            .property(key)
            .and_then(|data| data.downcast::<CFData>().ok())
        else {
            return;
        };
        // SAFETY: takes no arguments and only reads the keyboard type.
        let keyboard = u32::from(unsafe { LMGetKbdType() });
        for (modifiers, flags) in MODIFIER_LEVELS {
            for key in text_keys() {
                if let Some(typed) = translate(&data, key, modifiers, keyboard) {
                    map.entry(typed).or_insert(KeyStroke { key, flags });
                }
            }
        }
    }
}

/// The printable ASCII character a key types, if it types exactly one and is not a dead key.
fn translate(layout: &CFData, key: KeyCode, modifiers: u32, keyboard: u32) -> Option<u8> {
    let mut dead_key_state = 0;
    let mut typed = [0_u16; 4];
    let mut length = 0;
    // SAFETY: `layout` holds the source's `UCKeyboardLayout`, the out pointers are valid, and the
    // buffer length is the one passed.
    let status = unsafe {
        UCKeyTranslate(
            layout.byte_ptr(),
            key,
            KEY_ACTION_DOWN,
            modifiers,
            keyboard,
            TRANSLATE_OPTIONS,
            &mut dead_key_state,
            typed.len() as c_ulong,
            &mut length,
            typed.as_mut_ptr(),
        )
    };
    if status != 0 || dead_key_state != 0 || length != 1 {
        return None;
    }
    u8::try_from(typed[0])
        .ok()
        .filter(|byte| (0x20..=0x7E).contains(byte))
}

/// The keys that type each ASCII character now: the current layout first, then the user's
/// ASCII-capable one. Cached until either changes.
pub fn current(mtm: MainThreadMarker) -> Arc<LayoutMap> {
    static CACHE: Mutex<Option<(String, Arc<LayoutMap>)>> = Mutex::new(None);

    let sources = [InputSource::current(mtm), InputSource::ascii_capable(mtm)];
    let [current, ascii] = &sources;
    let id =
        |source: &Option<InputSource>| source.as_ref().map(InputSource::id).unwrap_or_default();
    let cache_key = format!("{}|{}", id(current), id(ascii));

    let mut cache = CACHE.lock();
    if let Some((key, map)) = &*cache
        && *key == cache_key
    {
        return map.clone();
    }
    let mut map = LayoutMap::with_capacity(PRINTABLE_ASCII);
    for source in sources.iter().flatten() {
        if map.len() < PRINTABLE_ASCII {
            source.merge_into(&mut map);
        }
    }
    let map = Arc::new(map);
    *cache = Some((cache_key, map.clone()));
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_keys_match_the_original_list() {
        let keys: Vec<_> = text_keys().collect();
        assert_eq!(keys.len(), 51);
        for excluded in [0x24, 0x30, 0x33] {
            assert!(!keys.contains(&excluded));
        }
    }
}
