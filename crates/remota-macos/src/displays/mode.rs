//! Display modes as plain values, and the choice of the mode that fits a request.

use std::collections::HashSet;

use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_graphics::CGDisplayMode;
use remota_core::json::{self, Object};
use serde_json::{Value, json};

/// Sizes are as the panel reports them, before any rotation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct DisplayMode {
    /// `IODisplayModeID`, unique among the modes a display offers.
    pub id: i32,
    pub width: i64,
    pub height: i64,
    pub pixel_width: i64,
    pub pixel_height: i64,
    pub refresh_rate: f64,
}

impl DisplayMode {
    pub fn from_native(mode: &CGDisplayMode) -> Self {
        let mode = Some(mode);
        Self {
            id: CGDisplayMode::io_display_mode_id(mode),
            width: CGDisplayMode::width(mode) as i64,
            height: CGDisplayMode::height(mode) as i64,
            pixel_width: CGDisplayMode::pixel_width(mode) as i64,
            pixel_height: CGDisplayMode::pixel_height(mode) as i64,
            refresh_rate: CGDisplayMode::refresh_rate(mode),
        }
    }

    pub fn from_object(o: &Object) -> Option<Self> {
        Some(Self {
            id: json::int(o, "id")?.try_into().ok()?,
            width: json::int(o, "width")?,
            height: json::int(o, "height")?,
            pixel_width: json::int(o, "pixelWidth")?,
            pixel_height: json::int(o, "pixelHeight")?,
            refresh_rate: json::double(o, "refreshRate")?,
        })
    }

    pub fn to_value(self) -> Value {
        json!({
            "id": self.id,
            "width": self.width,
            "height": self.height,
            "pixelWidth": self.pixel_width,
            "pixelHeight": self.pixel_height,
            "refreshRate": self.refresh_rate,
        })
    }

    /// The same size and rate; ids may differ between sessions.
    pub fn matches(&self, other: &Self) -> bool {
        (self.width, self.height) == (other.width, other.height)
            && (self.pixel_width, self.pixel_height) == (other.pixel_width, other.pixel_height)
            && (other.refresh_rate - self.refresh_rate).abs() < 0.01
    }

    pub fn has_scale(&self, scale: i64) -> bool {
        Some(self.pixel_width) == self.width.checked_mul(scale)
            && Some(self.pixel_height) == self.height.checked_mul(scale)
    }

    /// 1 or 2; `None` for the fractional scales the viewer cannot ask for.
    fn scale(&self) -> Option<i64> {
        [2, 1].into_iter().find(|scale| self.has_scale(*scale))
    }

    /// Whether a display with these bounds shows this mode turned by 90 degrees.
    pub fn is_rotated_in(&self, bounds: CGSize) -> bool {
        self.width != self.height
            && (bounds.width as i64, bounds.height as i64) == (self.height, self.width)
    }
}

pub(super) fn scale_factor(hi_dpi: bool) -> i64 {
    if hi_dpi { 2 } else { 1 }
}

/// CoreGraphics' own object for a mode, needed to switch to it.
#[derive(Clone)]
pub(super) struct NativeMode(pub CFRetained<CGDisplayMode>);

// SAFETY: a CGDisplayMode never changes after it is created, and CoreFoundation reference counts
// are atomic.
unsafe impl Send for NativeMode {}
// SAFETY: as above.
unsafe impl Sync for NativeMode {}

/// A mode a display offers.
#[derive(Clone)]
pub(super) struct OfferedMode {
    pub mode: DisplayMode,
    /// macOS considers it fit for a desktop.
    pub usable: bool,
    /// Always set for modes that come from CoreGraphics; only tests leave it out.
    pub native: Option<NativeMode>,
}

impl OfferedMode {
    pub fn from_native(native: CFRetained<CGDisplayMode>) -> Self {
        Self {
            mode: DisplayMode::from_native(&native),
            usable: CGDisplayMode::is_usable_for_desktop_gui(Some(&native)),
            native: Some(NativeMode(native)),
        }
    }
}

/// Never slower than the current rate or 60 Hz, whichever is lower. A rate of 0 means unspecified.
fn is_rate_compatible(rate: f64, current: f64) -> bool {
    let preferred = if current > 0.0 { current } else { 60.0 };
    (rate - current).abs() < 0.1 || rate >= preferred.min(60.0) - 0.1
}

/// `[width, height, scale]` of each distinct size to offer the viewer, the current one first.
pub(super) fn compatible_sizes(
    current: &DisplayMode,
    offered: &[OfferedMode],
    swap: bool,
) -> Vec<[i64; 3]> {
    let mut seen = HashSet::new();
    let fitting = offered
        .iter()
        .filter(|o| o.usable && is_rate_compatible(o.mode.refresh_rate, current.refresh_rate))
        .map(|o| &o.mode);
    std::iter::once(current)
        .chain(fitting)
        .filter_map(|mode| {
            let scale = mode.scale()?;
            Some(if swap {
                [mode.height, mode.width, scale]
            } else {
                [mode.width, mode.height, scale]
            })
        })
        .filter(|size| seen.insert(*size))
        .collect()
}

/// The mode of exactly this size, at the current rate if possible and else the nearest one.
pub(super) fn choose<'a>(
    current: &'a OfferedMode,
    offered: &'a [OfferedMode],
    swap: bool,
    (width, height): (i64, i64),
    hi_dpi: bool,
) -> Option<&'a OfferedMode> {
    let logical = if swap {
        (height, width)
    } else {
        (width, height)
    };
    let scale = scale_factor(hi_dpi);
    let fits =
        |o: &&OfferedMode| (o.mode.width, o.mode.height) == logical && o.mode.has_scale(scale);
    if fits(&current) {
        return Some(current);
    }
    let rate = current.mode.refresh_rate;
    let candidates: Vec<_> = offered.iter().filter(|o| o.usable && fits(o)).collect();
    let same_rate = candidates
        .iter()
        .find(|o| (o.mode.refresh_rate - rate).abs() < 0.1);
    let preferred = if rate > 0.0 { rate } else { 60.0 };
    let distance = |o: &&&OfferedMode| (o.mode.refresh_rate - preferred).abs();
    same_rate
        .or_else(|| {
            candidates
                .iter()
                .filter(|o| is_rate_compatible(o.mode.refresh_rate, rate))
                .min_by(|a, b| distance(a).total_cmp(&distance(b)))
        })
        .copied()
}

/// Finds a saved mode again, by its old id when that still means the same mode.
pub(super) fn find_saved<'a>(
    saved: &DisplayMode,
    offered: &'a [OfferedMode],
) -> Option<&'a OfferedMode> {
    let same = || offered.iter().filter(|o| saved.matches(&o.mode));
    same()
        .find(|o| o.mode.id == saved.id)
        .or_else(|| same().next())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn mode(
        id: i32,
        (width, height): (i64, i64),
        scale: i64,
        refresh_rate: f64,
    ) -> DisplayMode {
        DisplayMode {
            id,
            width,
            height,
            pixel_width: width * scale,
            pixel_height: height * scale,
            refresh_rate,
        }
    }

    pub fn offer(mode: DisplayMode) -> OfferedMode {
        OfferedMode {
            mode,
            usable: true,
            native: None,
        }
    }

    fn unusable(mode: DisplayMode) -> OfferedMode {
        OfferedMode {
            usable: false,
            ..offer(mode)
        }
    }

    /// Ports `testCompatibleDisplayModesFilteringAndDedup`.
    #[test]
    fn compatible_sizes_filter_and_deduplicate() {
        let current = mode(0, (1920, 1080), 2, 120.0);
        let fractional = DisplayMode {
            pixel_width: 1500,
            pixel_height: 750,
            ..mode(0, (1000, 500), 1, 60.0)
        };
        let offered = [
            offer(mode(0, (1920, 1080), 2, 60.0)), // the current size at another rate
            offer(mode(0, (1920, 1080), 1, 60.0)), // fits
            offer(mode(0, (1920, 1080), 1, 120.0)), // the same size again
            offer(mode(0, (2560, 1440), 2, 30.0)), // too slow
            unusable(mode(0, (1280, 720), 1, 60.0)), // not for a desktop
            offer(fractional),                     // neither 1x nor 2x
            offer(mode(0, (1440, 900), 2, 60.0)),  // fits
        ];
        assert_eq!(
            compatible_sizes(&current, &offered, false),
            [[1920, 1080, 2], [1920, 1080, 1], [1440, 900, 2]]
        );
        assert_eq!(
            compatible_sizes(&current, &offered, true),
            [[1080, 1920, 2], [1080, 1920, 1], [900, 1440, 2]]
        );
        assert!(is_rate_compatible(0.0, 0.0));
        assert!(is_rate_compatible(60.0, 0.0));
        assert!(!is_rate_compatible(30.0, 0.0));
    }

    #[test]
    fn slow_displays_accept_their_own_rate() {
        assert!(is_rate_compatible(30.0, 30.0));
        assert!(is_rate_compatible(50.0, 30.0));
        assert!(!is_rate_compatible(24.0, 30.0));
        assert!(!is_rate_compatible(50.0, 120.0));
        assert!(is_rate_compatible(59.94, 60.0));
    }

    fn chosen(
        current: DisplayMode,
        offered: &[OfferedMode],
        swap: bool,
        size: (i64, i64),
        hi_dpi: bool,
    ) -> Option<i32> {
        choose(&offer(current), offered, swap, size, hi_dpi).map(|o| o.mode.id)
    }

    #[test]
    fn choice_prefers_the_current_mode_then_its_rate_then_the_nearest_rate() {
        let current = mode(1, (1920, 1080), 2, 120.0);
        let offered = [
            offer(mode(2, (1920, 1080), 2, 60.0)),
            offer(mode(3, (1440, 900), 2, 60.0)),
            offer(mode(4, (1440, 900), 2, 120.0)),
            offer(mode(5, (1280, 800), 2, 60.0)),
            offer(mode(6, (1280, 800), 2, 100.0)),
            offer(mode(7, (1024, 768), 2, 30.0)),
            unusable(mode(8, (800, 600), 2, 120.0)),
        ];
        assert_eq!(
            chosen(current, &offered, false, (1920, 1080), true),
            Some(1)
        );
        assert_eq!(chosen(current, &offered, false, (1440, 900), true), Some(4));
        assert_eq!(chosen(current, &offered, false, (1280, 800), true), Some(6));
        assert_eq!(
            chosen(current, &offered, false, (1024, 768), true),
            None,
            "too slow"
        );
        assert_eq!(
            chosen(current, &offered, false, (800, 600), true),
            None,
            "not for a desktop"
        );
        assert_eq!(
            chosen(current, &offered, false, (1440, 900), false),
            None,
            "no 1x version"
        );
    }

    #[test]
    fn choice_on_a_rotated_display_swaps_the_request() {
        let current = mode(1, (1920, 1080), 1, 60.0);
        let offered = [offer(mode(2, (1600, 900), 1, 60.0))];
        assert!(current.is_rotated_in(CGSize::new(1080.0, 1920.0)));
        assert!(!current.is_rotated_in(CGSize::new(1920.0, 1080.0)));
        assert_eq!(chosen(current, &offered, true, (900, 1600), false), Some(2));
        assert_eq!(chosen(current, &offered, true, (1600, 900), false), None);
    }

    #[test]
    fn choice_without_a_known_rate_aims_for_sixty() {
        let current = mode(1, (1920, 1080), 1, 0.0);
        let offered = [
            offer(mode(2, (1280, 720), 1, 144.0)),
            offer(mode(3, (1280, 720), 1, 60.0)),
            offer(mode(4, (1280, 720), 1, 30.0)),
        ];
        assert_eq!(
            chosen(current, &offered, false, (1280, 720), false),
            Some(3)
        );
    }

    #[test]
    fn saved_modes_are_found_by_id_then_by_shape() {
        let offered = [
            offer(mode(5, (1440, 900), 2, 60.0)),
            offer(mode(6, (1440, 900), 2, 60.0)),
            offer(mode(7, (1280, 800), 2, 60.0)),
        ];
        let find = |id| find_saved(&mode(id, (1440, 900), 2, 60.004), &offered).map(|o| o.mode.id);
        assert_eq!(find(6), Some(6));
        assert_eq!(
            find(7),
            Some(5),
            "an id that now means another mode is not trusted"
        );
        assert!(find_saved(&mode(5, (1440, 900), 2, 59.0), &offered).is_none());
    }
}
