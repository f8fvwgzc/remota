//! What the displays keep in `settings.json`: the virtual display and the modes to put back.

use std::collections::BTreeMap;

use remota_core::json::{self, Object};
use remota_core::{PlatformError, Result};
use serde_json::{Map, Value};

use super::mode::{DisplayMode, scale_factor};

const MIN_WIDTH: i64 = 640;
const MIN_HEIGHT: i64 = 600;

/// The key virtual display modes are saved under, and its stable id.
pub(super) const VIRTUAL_KEY: &str = "virtual";

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct VirtualSpec {
    pub width: i64,
    pub height: i64,
    pub hi_dpi: bool,
    pub refresh_rate: f64,
}

impl VirtualSpec {
    pub fn new((width, height): (i64, i64), hi_dpi: bool, refresh_rate: Option<f64>) -> Self {
        Self {
            width,
            height,
            hi_dpi,
            refresh_rate: virtual_rate(refresh_rate),
        }
    }

    fn from_object(o: &Object) -> Option<Self> {
        let size = (json::int(o, "width")?, json::int(o, "height")?);
        Some(Self::new(
            size,
            json::bool(o, "hiDPI")?,
            json::double(o, "refreshRate"),
        ))
    }

    fn to_value(self) -> Value {
        let mut o = Map::new();
        o.insert("width".into(), self.width.into());
        o.insert("height".into(), self.height.into());
        o.insert("hiDPI".into(), self.hi_dpi.into());
        if self.refresh_rate > 60.0 {
            o.insert("refreshRate".into(), self.refresh_rate.into());
        }
        Value::Object(o)
    }

    /// Whether `mode` has exactly this size and scale, whatever its rate.
    pub fn has_size_of(&self, mode: &DisplayMode) -> bool {
        (self.width, self.height) == (mode.width, mode.height)
            && mode.has_scale(scale_factor(self.hi_dpi))
    }
}

/// Virtual displays run at 60 or 120 Hz.
pub(super) fn virtual_rate(requested: Option<f64>) -> f64 {
    if requested.is_some_and(|rate| rate.is_finite() && rate > 60.0) {
        120.0
    } else {
        60.0
    }
}

fn size_limit(hi_dpi: bool) -> i64 {
    if hi_dpi { 4096 } else { 8192 }
}

pub(super) fn is_size_allowed(width: i64, height: i64, hi_dpi: bool) -> bool {
    let allowed = 1..=size_limit(hi_dpi);
    allowed.contains(&width) && allowed.contains(&height)
}

pub(super) fn size_error(hi_dpi: bool, status: u16) -> PlatformError {
    let limit = size_limit(hi_dpi);
    PlatformError::new(
        format!("Display dimensions must be between 1 and {limit} pixels per side."),
        status,
    )
}

/// Scales a size too small for a desktop up, keeping its shape and an even number of pixels.
pub(super) fn normalized_size(width: i64, height: i64, hi_dpi: bool) -> Option<(i64, i64)> {
    if !is_size_allowed(width, height, hi_dpi) {
        return None;
    }
    if width >= MIN_WIDTH && height >= MIN_HEIGHT {
        return Some((width, height));
    }
    let scale = (MIN_WIDTH as f64 / width as f64).max(MIN_HEIGHT as f64 / height as f64);
    let even = |side: i64| (side as f64 * scale / 2.0).round() as i64 * 2;
    let (width, height) = (even(width).max(MIN_WIDTH), even(height).max(MIN_HEIGHT));
    is_size_allowed(width, height, hi_dpi).then_some((width, height))
}

pub(super) fn validated_size(width: i64, height: i64, hi_dpi: bool) -> Result<(i64, i64)> {
    normalized_size(width, height, hi_dpi).ok_or_else(|| size_error(hi_dpi, 400))
}

type Modes = BTreeMap<String, DisplayMode>;

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct DisplaySettings {
    pub virtual_display: Option<VirtualSpec>,
    /// The mode each display had before Remota changed it, by stable id.
    pub original_modes: Option<Modes>,
    /// The mode Remota switched each display to.
    pub applied_modes: Option<Modes>,
}

impl DisplaySettings {
    pub fn from_object(root: &Object) -> Self {
        let modes = |key: &str| {
            let saved = root.get(key)?.as_object()?.iter();
            Some(
                saved
                    .filter_map(|(k, v)| {
                        Some((k.clone(), DisplayMode::from_object(v.as_object()?)?))
                    })
                    .collect(),
            )
        };
        Self {
            virtual_display: root
                .get("virtualDisplay")
                .and_then(Value::as_object)
                .and_then(VirtualSpec::from_object),
            original_modes: modes("originalModes"),
            applied_modes: modes("appliedModes"),
        }
    }

    /// Replaces this part of the settings file and leaves the rest alone.
    pub fn write_to(&self, root: &mut Object) {
        let modes = |modes: &Modes| {
            modes
                .iter()
                .map(|(k, v)| (k.clone(), v.to_value()))
                .collect::<Value>()
        };
        let mut set = |key: &str, value: Option<Value>| match value {
            Some(value) => drop(root.insert(key.into(), value)),
            None => drop(root.remove(key)),
        };
        set(
            "virtualDisplay",
            self.virtual_display.map(VirtualSpec::to_value),
        );
        set("originalModes", self.original_modes.as_ref().map(modes));
        set("appliedModes", self.applied_modes.as_ref().map(modes));
    }

    pub fn original(&self, key: &str) -> Option<&DisplayMode> {
        self.original_modes.as_ref()?.get(key)
    }

    pub fn applied(&self, key: &str) -> Option<&DisplayMode> {
        self.applied_modes.as_ref()?.get(key)
    }

    /// Remembers the mode to go back to. A second change keeps the first original.
    pub fn record_change(
        &mut self,
        key: &str,
        original: DisplayMode,
        applied: Option<DisplayMode>,
    ) {
        self.original_modes
            .get_or_insert_default()
            .entry(key.into())
            .or_insert(original);
        if let Some(applied) = applied {
            self.applied_modes
                .get_or_insert_default()
                .insert(key.into(), applied);
        }
    }

    pub fn forget_change(&mut self, key: &str) {
        for modes in [&mut self.original_modes, &mut self.applied_modes]
            .into_iter()
            .flatten()
        {
            modes.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::mode::tests::mode;
    use super::*;

    fn object(value: Value) -> Object {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn sizes_within_limits_are_kept() {
        assert_eq!(normalized_size(640, 600, false), Some((640, 600)));
        assert_eq!(normalized_size(8192, 8192, false), Some((8192, 8192)));
        assert_eq!(normalized_size(4096, 4096, true), Some((4096, 4096)));
        assert_eq!(normalized_size(1513, 981, true), Some((1513, 981)));
    }

    #[test]
    fn small_sizes_grow_in_proportion() {
        assert_eq!(normalized_size(390, 844, true), Some((640, 1386)));
        assert_eq!(normalized_size(844, 390, true), Some((1298, 600)));
        assert_eq!(normalized_size(1, 1, false), Some((640, 640)));
    }

    #[test]
    fn impossible_sizes_are_refused() {
        for (width, height, hi_dpi) in [
            (0, 600, false),
            (640, -1, false),
            (8193, 600, false),
            (4097, 600, true),
            (1, 8192, false),
            (i64::MAX, i64::MAX, false),
            (i64::MIN, 600, true),
        ] {
            assert_eq!(
                normalized_size(width, height, hi_dpi),
                None,
                "{width}x{height}"
            );
        }
        let error = validated_size(4097, 600, true).unwrap_err();
        assert_eq!(
            (error.message.as_str(), error.status),
            (
                "Display dimensions must be between 1 and 4096 pixels per side.",
                400
            )
        );
        assert!(
            validated_size(0, 1, false)
                .unwrap_err()
                .message
                .contains("8192")
        );
    }

    #[test]
    fn virtual_displays_run_at_60_or_120() {
        for rate in [
            None,
            Some(0.0),
            Some(30.0),
            Some(60.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
        ] {
            assert_eq!(virtual_rate(rate), 60.0, "{rate:?}");
        }
        for rate in [60.1, 90.0, 120.0, 240.0] {
            assert_eq!(virtual_rate(Some(rate)), 120.0, "{rate}");
        }
    }

    #[test]
    fn settings_round_trip_and_keep_other_keys() {
        let mut settings = DisplaySettings {
            virtual_display: Some(VirtualSpec::new((1440, 900), true, Some(120.0))),
            ..Default::default()
        };
        settings.record_change(
            "abc",
            mode(5, (1920, 1080), 2, 60.0),
            Some(mode(6, (1440, 900), 2, 60.0)),
        );
        let mut root = object(json!({"directNetwork": {"enabled": true}}));
        settings.write_to(&mut root);
        assert_eq!(root["directNetwork"]["enabled"], true);
        assert_eq!(
            root["virtualDisplay"],
            json!({"width": 1440, "height": 900, "hiDPI": true, "refreshRate": 120.0})
        );
        assert_eq!(DisplaySettings::from_object(&root), settings);

        DisplaySettings::default().write_to(&mut root);
        assert_eq!(
            Value::Object(root),
            json!({"directNetwork": {"enabled": true}})
        );
    }

    #[test]
    fn a_60_hz_virtual_display_is_saved_without_a_rate() {
        let spec = VirtualSpec::new((800, 600), false, None);
        assert_eq!(
            spec.to_value(),
            json!({"width": 800, "height": 600, "hiDPI": false})
        );
    }

    #[test]
    fn reads_the_original_file_format_and_skips_damaged_entries() {
        let good = json!({"id": 5, "width": 1920, "height": 1080, "pixelWidth": 3840, "pixelHeight": 2160, "refreshRate": 60});
        let mut huge_id = good.clone();
        huge_id["id"] = json!(1_i64 << 40);
        let mut no_rate = good.clone();
        no_rate.as_object_mut().unwrap().remove("refreshRate");
        let settings = DisplaySettings::from_object(&object(json!({
            "virtualDisplay": {"width": 1, "height": 2, "hiDPI": 1},
            "originalModes": {"a": good, "b": huge_id, "c": no_rate, "d": 7},
            "appliedModes": [],
        })));
        assert_eq!(settings.virtual_display, None, "hiDPI must be a boolean");
        assert_eq!(
            settings
                .original_modes
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            [("a".into(), mode(5, (1920, 1080), 2, 60.0))]
        );
        assert_eq!(settings.applied_modes, None);
    }

    #[test]
    fn the_first_original_mode_wins() {
        let (first, second, third) = (
            mode(1, (1920, 1080), 1, 60.0),
            mode(2, (1600, 900), 1, 60.0),
            mode(3, (1280, 720), 1, 60.0),
        );
        let mut settings = DisplaySettings::default();
        settings.record_change("a", first, Some(second));
        settings.record_change("a", second, Some(third));
        assert_eq!(
            (settings.original("a"), settings.applied("a")),
            (Some(&first), Some(&third))
        );
        settings.forget_change("a");
        assert_eq!(
            (settings.original("a"), settings.applied("a")),
            (None, None)
        );
    }
}
