//! Recognises the system cursor by its picture and names it the way CSS does.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::OnceLock;

use objc2::rc::{Retained, autoreleasepool};
use objc2::{ClassType, MainThreadMarker, msg_send};
use objc2_app_kit::{NSBitmapImageRep, NSColorSpace, NSCursor};
use objc2_core_graphics::CGColorSpace;

use crate::main_thread;

const DEFAULT_SHAPE: &str = "default";
const MAX_PLANES: usize = 5;
const MAX_CACHED_COLOR_SPACES: usize = 64;

/// The CSS name of the cursor on screen now. Hops to the main thread.
///
/// Each look leaves about 600 KB of autoreleased pictures. The main thread's own pool may only be
/// emptied when the app gets its next event, which can take long, so this uses a pool of its own.
pub(super) fn current_shape() -> &'static str {
    main_thread::run_sync(|mtm| autoreleasepool(|_| shape_on_screen(mtm)))
}

fn shape_on_screen(mtm: MainThreadMarker) -> &'static str {
    if !system_cursors_exist() {
        return DEFAULT_SHAPE;
    }
    #[allow(deprecated)] // There is no other way to see another app's cursor.
    NSCursor::currentSystemCursor().map_or(DEFAULT_SHAPE, |cursor| shape_of(&cursor, mtm))
}

/// They do not before the process has an `NSApplication`, which the bindings do not expect.
fn system_cursors_exist() -> bool {
    // SAFETY: the method's real signature, except that the result may be null.
    let arrow: Option<Retained<NSCursor>> = unsafe { msg_send![NSCursor::class(), arrowCursor] };
    arrow.is_some()
}

fn shape_of(cursor: &NSCursor, mtm: MainThreadMarker) -> &'static str {
    static KNOWN: OnceLock<HashMap<u64, &'static str>> = OnceLock::new();
    let known = KNOWN.get_or_init(|| known_shapes(mtm));
    fingerprint(cursor, mtm)
        .and_then(|hash| known.get(&hash).copied())
        .unwrap_or(DEFAULT_SHAPE)
}

fn known_shapes(mtm: MainThreadMarker) -> HashMap<u64, &'static str> {
    let mut shapes = HashMap::new();
    for (cursor, name) in system_cursors() {
        if let Some(hash) = fingerprint(&cursor, mtm) {
            shapes.entry(hash).or_insert(name);
        }
    }
    shapes
}

#[allow(deprecated)] // These are the resize cursors other apps still show.
fn system_cursors() -> [(Retained<NSCursor>, &'static str); 14] {
    [
        (NSCursor::arrowCursor(), DEFAULT_SHAPE),
        (NSCursor::IBeamCursor(), "text"),
        (NSCursor::IBeamCursorForVerticalLayout(), "text"),
        (NSCursor::pointingHandCursor(), "pointer"),
        (NSCursor::openHandCursor(), "grab"),
        (NSCursor::closedHandCursor(), "grabbing"),
        (NSCursor::resizeLeftRightCursor(), "ew-resize"),
        (NSCursor::resizeLeftCursor(), "ew-resize"),
        (NSCursor::resizeRightCursor(), "ew-resize"),
        (NSCursor::resizeUpDownCursor(), "ns-resize"),
        (NSCursor::resizeUpCursor(), "ns-resize"),
        (NSCursor::resizeDownCursor(), "ns-resize"),
        (NSCursor::crosshairCursor(), "crosshair"),
        (NSCursor::operationNotAllowedCursor(), "not-allowed"),
    ]
}

/// FNV-1a, except that whole words are mixed at once.
struct Fingerprint(u64);

impl Fingerprint {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn word(&mut self, word: u64) {
        self.0 = (self.0 ^ word).wrapping_mul(0x0100_0000_01b3);
    }

    fn byte(&mut self, byte: u8) {
        self.word(byte.into());
    }

    fn number(&mut self, number: u64) {
        number
            .to_le_bytes()
            .into_iter()
            .for_each(|byte| self.byte(byte));
    }

    fn text(&mut self, text: &str) {
        self.number(text.len() as u64);
        text.bytes().for_each(|byte| self.byte(byte));
    }

    fn bytes(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        words
            .iter()
            .for_each(|word| self.word(u64::from_le_bytes(*word)));
        rest.iter().for_each(|byte| self.byte(*byte));
    }
}

fn fingerprint(cursor: &NSCursor, mtm: MainThreadMarker) -> Option<u64> {
    let mut hash = Fingerprint::new();
    let (hot_spot, image) = (cursor.hotSpot(), cursor.image());
    let size = image.size();
    for value in [hot_spot.x, hot_spot.y, size.width, size.height] {
        // Adding zero turns -0.0 into 0.0.
        hash.number((value + 0.0).to_bits());
    }
    let bitmaps: Option<Vec<_>> = image
        .representations()
        .iter()
        .map(|rep| Bitmap::new(rep.downcast::<NSBitmapImageRep>().ok()?))
        .collect();
    match bitmaps {
        Some(bitmaps) if !bitmaps.is_empty() => {
            hash.byte(1);
            hash.number(bitmaps.len() as u64);
            bitmaps
                .iter()
                .for_each(|bitmap| bitmap.mix_into(&mut hash, mtm));
        }
        _ => {
            let tiff = image.TIFFRepresentation()?;
            hash.byte(2);
            hash.bytes(&tiff.to_vec());
        }
    }
    Some(hash.0)
}

/// A bitmap whose pixels can be read directly.
struct Bitmap {
    rep: Retained<NSBitmapImageRep>,
    planes: Vec<NonNull<u8>>,
}

impl Bitmap {
    fn new(rep: Retained<NSBitmapImageRep>) -> Option<Self> {
        if rep.pixelsWide() <= 0 || rep.pixelsHigh() <= 0 || rep.bitsPerPixel() <= 0 {
            return None;
        }
        let first = NonNull::new(rep.bitmapData())?;
        if !rep.isPlanar() {
            return Some(Self {
                rep,
                planes: vec![first],
            });
        }
        let count = usize::try_from(rep.numberOfPlanes())
            .ok()
            .filter(|n| (1..=MAX_PLANES).contains(n))?;
        let mut planes = [ptr::null_mut(); MAX_PLANES];
        // SAFETY: the method fills an array of five pointers.
        unsafe { rep.getBitmapDataPlanes(NonNull::from(&mut planes).cast()) };
        let planes = planes[..count]
            .iter()
            .map(|plane| NonNull::new(*plane))
            .collect::<Option<_>>()?;
        Some(Self { rep, planes })
    }

    fn mix_into(&self, hash: &mut Fingerprint, mtm: MainThreadMarker) {
        let rep = &self.rep;
        let planar = rep.isPlanar();
        for value in [
            rep.pixelsWide(),
            rep.pixelsHigh(),
            rep.bitsPerPixel(),
            rep.bitsPerSample(),
            rep.samplesPerPixel(),
        ] {
            hash.number(value as u64);
        }
        hash.number(rep.bitmapFormat().0 as u64);
        hash.byte(planar.into());
        hash.number(rep.numberOfPlanes() as u64);
        hash.text(&rep.colorSpaceName().to_string());
        hash.number(color_space_fingerprint(rep.colorSpace(), mtm));

        let bits = if planar && rep.bitsPerSample() > 0 {
            rep.bitsPerSample()
        } else {
            rep.bitsPerPixel()
        };
        let stride = rep.bytesPerRow().max(0) as usize;
        let row_bytes = ((rep.pixelsWide() * bits + 7) / 8).max(0) as usize;
        for (index, plane) in self.planes.iter().enumerate() {
            if planar {
                hash.number(index as u64);
            }
            for row in 0..rep.pixelsHigh() as usize {
                // SAFETY: AppKit keeps `bytesPerRow * pixelsHigh` readable bytes per plane alive as
                // long as `rep`, and the row is cut to `bytesPerRow`.
                hash.bytes(unsafe {
                    slice::from_raw_parts(plane.add(row * stride).as_ptr(), row_bytes.min(stride))
                });
            }
        }
    }
}

fn color_space_fingerprint(space: Retained<NSColorSpace>, _mtm: MainThreadMarker) -> u64 {
    thread_local! {
        static CACHE: RefCell<Vec<(Retained<NSColorSpace>, u64)>> = const { RefCell::new(Vec::new()) };
    }
    CACHE.with_borrow_mut(|cache| {
        if let Some((_, hash)) = cache.iter().find(|(known, _)| *known == space) {
            return *hash;
        }
        let hash = hash_color_space(&space);
        if cache.len() >= MAX_CACHED_COLOR_SPACES {
            cache.clear();
        }
        cache.push((space, hash));
        hash
    })
}

fn hash_color_space(space: &NSColorSpace) -> u64 {
    let mut hash = Fingerprint::new();
    hash.number(space.colorSpaceModel().0 as u64);
    hash.number(space.numberOfColorComponents() as u64);
    let name = space
        .CGColorSpace()
        .and_then(|space| CGColorSpace::name(Some(&space)));
    hash.byte(name.is_some().into());
    if let Some(name) = name {
        hash.text(&name.to_string());
    }
    let profile = space.ICCProfileData();
    hash.byte(profile.is_some().into());
    if let Some(profile) = profile {
        let profile = profile.to_vec();
        hash.number(profile.len() as u64);
        hash.bytes(&profile);
    }
    hash.0
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        fn NSApplicationLoad() -> bool;
    }

    fn bytes_in_use() -> usize {
        // SAFETY: a plain structure the call fills in; null means all of the process's memory.
        unsafe {
            let mut statistics: libc::malloc_statistics_t = std::mem::zeroed();
            libc::malloc_zone_statistics(ptr::null_mut(), &mut statistics);
            statistics.size_in_use
        }
    }

    #[test]
    fn looking_at_the_cursor_all_the_time_uses_no_memory() {
        // SAFETY: creates the application object the cursors belong to, without any window.
        main_thread::run_sync(|_| assert!(unsafe { NSApplicationLoad() }));
        current_shape();
        let before = bytes_in_use();
        for _ in 0..500 {
            current_shape();
        }
        let grown = bytes_in_use().saturating_sub(before);
        // Leaves room for the tests that run at the same time.
        assert!(grown < 500 * 200_000, "{grown} bytes more");
    }

    #[test]
    fn known_cursors_have_distinct_stable_fingerprints_and_css_names() {
        main_thread::run_sync(|mtm| {
            // SAFETY: creates the application object the cursors belong to, without any window.
            assert!(unsafe { NSApplicationLoad() } && system_cursors_exist());
            let mut seen = HashSet::new();
            let cursors = system_cursors();
            for (index, (cursor, name)) in cursors.iter().enumerate() {
                let hash = fingerprint(cursor, mtm);
                assert!(hash.is_some(), "{index} {name}");
                assert_eq!(hash, fingerprint(cursor, mtm), "{index} {name}");
                assert!(
                    seen.insert(hash),
                    "{index} {name} looks like another cursor"
                );
                assert_eq!(shape_of(cursor, mtm), *name, "{index}");
            }
            assert_eq!(seen.len(), cursors.len());
        });
    }
}
