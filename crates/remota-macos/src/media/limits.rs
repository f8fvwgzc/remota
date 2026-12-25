//! What a decoder level allows, and the capture size that fits it.

use objc2_core_foundation::CFString;
use objc2_video_toolbox::*;

/// H.264 counts 16x16 macroblocks; HEVC counts luma samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CaptureLimits {
    pub block_size: i64,
    pub max_blocks_per_frame: i64,
    pub max_blocks_per_second: i64,
}

const MIN_HEVC_LEVEL: i64 = 90;
const DEFAULT_HEVC_LEVEL: i64 = 153;

/// Level, luma samples per picture, luma samples per second.
const HEVC_LEVELS: [(i64, i64, i64); 10] = [
    (MIN_HEVC_LEVEL, 552_960, 16_588_800),
    (93, 983_040, 33_177_600),
    (120, 2_228_224, 66_846_720),
    (123, 2_228_224, 133_693_440),
    (150, 8_912_896, 267_386_880),
    (DEFAULT_HEVC_LEVEL, 8_912_896, 534_773_760),
    (156, 8_912_896, 1_069_547_520),
    (180, 35_651_584, 1_069_547_520),
    (183, 35_651_584, 2_139_095_040),
    (186, 35_651_584, 4_278_190_080),
];

/// Level, macroblocks per picture, macroblocks per second (H.264 Table A-1).
const H264_LEVELS: [(i64, i64, i64); 12] = [
    (0x1e, 1620, 40_500),
    (0x1f, 3600, 108_000),
    (0x20, 5120, 216_000),
    (0x28, 8192, 245_760),
    (0x29, 8192, 245_760),
    (0x2a, 8704, 522_240),
    (0x32, 22_080, 589_824),
    (0x33, 36_864, 983_040),
    (0x34, 36_864, 2_073_600),
    (0x3c, 139_264, 4_177_920),
    (0x3d, 139_264, 8_355_840),
    (0x3e, 139_264, 16_711_680),
];

/// The highest level not above `level`, or the lowest one there is.
fn floor_match(levels: &[(i64, i64, i64)], level: i64, block_size: i64) -> CaptureLimits {
    let &(_, max_blocks_per_frame, max_blocks_per_second) = levels
        .iter()
        .rev()
        .find(|row| row.0 <= level)
        .unwrap_or(&levels[0]);
    CaptureLimits {
        block_size,
        max_blocks_per_frame,
        max_blocks_per_second,
    }
}

/// The better of the level in the SDP and the one the viewer measured itself.
pub(super) fn hevc_limits(fmtp: &str, verified_level: Option<i64>) -> CaptureLimits {
    let (mut level_id, mut max_recv_level_id) = (None, None);
    for part in fmtp.split(';') {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        let Ok(value) = value.trim().parse::<i64>() else {
            continue;
        };
        match key.trim().to_lowercase().as_str() {
            "max-recv-level-id" => max_recv_level_id = Some(value),
            "level-id" => level_id = Some(value),
            _ => {}
        }
    }
    let verified = verified_level.filter(|level| *level >= MIN_HEVC_LEVEL);
    let level = max_recv_level_id
        .or(level_id)
        .max(verified)
        .unwrap_or(DEFAULT_HEVC_LEVEL);
    floor_match(&HEVC_LEVELS, level, 1)
}

/// A VideoToolbox profile constant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Profile(pub &'static CFString);

// SAFETY: the profile constants are immutable strings that live as long as the process.
unsafe impl Send for Profile {}

impl Profile {
    pub(super) fn hevc_main() -> Self {
        // SAFETY: a constant of the linked framework.
        Self(unsafe { kVTProfileLevel_HEVC_Main_AutoLevel })
    }
}

/// Reads a `profile-level-id` such as `64002a`.
pub(super) fn h264_profile_and_limits(profile_level_id: &str) -> (Profile, CaptureLimits) {
    let id = profile_level_id.to_lowercase();
    let (profile, level) = match id.is_ascii() && id.len() == 6 {
        true => (&id[..2], &id[4..]),
        false => ("64", "32"),
    };
    let level = i64::from_str_radix(level, 16).ok();
    let limits = floor_match(&H264_LEVELS, level.unwrap_or(0x32), 16);
    (Profile(h264_profile(profile, level)), limits)
}

fn h264_profile(profile: &str, level: Option<i64>) -> &'static CFString {
    let level = level.unwrap_or(if profile == "64" { 0x32 } else { 0 });
    // SAFETY: constants of the linked framework.
    unsafe {
        match (profile, level) {
            ("42", 0x1e) => kVTProfileLevel_H264_Baseline_3_0,
            ("42", 0x1f) => kVTProfileLevel_H264_Baseline_3_1,
            ("42", 0x20) => kVTProfileLevel_H264_Baseline_3_2,
            ("42", 0x28) => kVTProfileLevel_H264_Baseline_4_0,
            ("42", 0x29) => kVTProfileLevel_H264_Baseline_4_1,
            ("42", 0x2a) => kVTProfileLevel_H264_Baseline_4_2,
            ("42", 0x32) => kVTProfileLevel_H264_Baseline_5_0,
            ("42", 0x33) => kVTProfileLevel_H264_Baseline_5_1,
            ("42", 0x34) => kVTProfileLevel_H264_Baseline_5_2,
            ("4d", 0x1e) => kVTProfileLevel_H264_Main_3_0,
            ("4d", 0x1f) => kVTProfileLevel_H264_Main_3_1,
            ("4d", 0x20) => kVTProfileLevel_H264_Main_3_2,
            ("4d", 0x28) => kVTProfileLevel_H264_Main_4_0,
            ("4d", 0x29) => kVTProfileLevel_H264_Main_4_1,
            ("4d", 0x2a) => kVTProfileLevel_H264_Main_4_2,
            ("4d", 0x32) => kVTProfileLevel_H264_Main_5_0,
            ("4d", 0x33) => kVTProfileLevel_H264_Main_5_1,
            ("4d", 0x34) => kVTProfileLevel_H264_Main_5_2,
            ("4d", _) => kVTProfileLevel_H264_Main_AutoLevel,
            // High uses the level below when the exact one has no constant.
            ("64", ..=0x1e) => kVTProfileLevel_H264_High_3_0,
            ("64", 0x1f) => kVTProfileLevel_H264_High_3_1,
            ("64", 0x20..=0x27) => kVTProfileLevel_H264_High_3_2,
            ("64", 0x28) => kVTProfileLevel_H264_High_4_0,
            ("64", 0x29) => kVTProfileLevel_H264_High_4_1,
            ("64", 0x2a..=0x31) => kVTProfileLevel_H264_High_4_2,
            ("64", 0x32) => kVTProfileLevel_H264_High_5_0,
            ("64", 0x33) => kVTProfileLevel_H264_High_5_1,
            ("64", 0x34) => kVTProfileLevel_H264_High_5_2,
            ("64", _) => kVTProfileLevel_H264_High_AutoLevel,
            _ => kVTProfileLevel_H264_Baseline_AutoLevel,
        }
    }
}

fn even(size: i64) -> i64 {
    (size / 2 * 2).max(2)
}

fn scaled(size: i64, scale: f64) -> i64 {
    even((size as f64 * scale) as i64)
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// The largest even size with the display's shape that the decoder level and the viewer's own
/// maximum allow at this frame rate.
pub(super) fn fitted_pixel_size(
    (width, height): (i64, i64),
    fps: i64,
    limits: &CaptureLimits,
    max_size: Option<(i64, i64)>,
) -> (i64, i64) {
    let (width, height) = (even(width), even(height));
    let (max_width, max_height) = max_size.unwrap_or_default();
    let within = |size: i64, max: i64| max <= 0 || size <= max;
    let budget = limits
        .max_blocks_per_frame
        .min(limits.max_blocks_per_second / fps.max(1));
    let blocks = |size: i64| (size + limits.block_size - 1) / limits.block_size;
    let fits = |(w, h): (i64, i64)| {
        within(w, max_width) && within(h, max_height) && blocks(w) * blocks(h) <= budget
    };
    if fits((width, height)) {
        return (width, height);
    }
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..50 {
        let scale = (low + high) / 2.0;
        if fits((scaled(width, scale), scaled(height, scale))) {
            low = scale;
        } else {
            high = scale;
        }
    }
    let (w, h) = (scaled(width, low), scaled(height, low));
    // Prefer the display's exact shape when it exists on the even pixel grid.
    let divisor = gcd(width, height);
    let unit = (width / divisor * 2, height / divisor * 2);
    match (w / unit.0).min(h / unit.1) {
        0 => (w, h),
        units => (unit.0 * units, unit.1 * units),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H264_52: CaptureLimits = CaptureLimits {
        block_size: 16,
        max_blocks_per_frame: 36_864,
        max_blocks_per_second: 2_073_600,
    };

    #[test]
    fn a_size_within_the_level_is_kept() {
        assert_eq!(
            fitted_pixel_size((1920, 1080), 60, &H264_52, None),
            (1920, 1080)
        );
        assert_eq!(
            fitted_pixel_size((1921, 1081), 60, &H264_52, None),
            (1920, 1080)
        );
        assert_eq!(fitted_pixel_size((0, -4), 60, &H264_52, None), (2, 2));
    }

    #[test]
    fn an_oversized_picture_keeps_its_shape() {
        let level_31 = h264_profile_and_limits("42e01f").1;
        for native in [
            (3840, 2160),
            (3456, 2234),
            (5120, 2880),
            (1080, 1920),
            (6016, 3384),
        ] {
            for fps in [30, 60, 120] {
                let (w, h) = fitted_pixel_size(native, fps, &level_31, None);
                assert_eq!((w % 2, h % 2), (0, 0));
                assert!(
                    (w + 15) / 16 * ((h + 15) / 16) <= 108_000 / fps,
                    "{native:?} {fps}: {w}x{h}"
                );
                let (wanted, got) = (native.0 as f64 / native.1 as f64, w as f64 / h as f64);
                assert!(
                    (wanted / got - 1.0).abs() < 0.02,
                    "{native:?} {fps}: {w}x{h}"
                );
            }
        }
        assert_eq!(
            fitted_pixel_size((3840, 2160), 30, &level_31, None),
            (1280, 720)
        );
    }

    #[test]
    fn the_viewers_maximum_is_respected() {
        assert_eq!(
            fitted_pixel_size((3840, 2160), 60, &H264_52, Some((1920, 1200))),
            (1920, 1080)
        );
        assert_eq!(
            fitted_pixel_size((3840, 2160), 30, &H264_52, Some((0, 0))),
            (3840, 2160)
        );
        let (w, h) = fitted_pixel_size((1920, 1080), 60, &H264_52, Some((320, 320)));
        assert_eq!((w, h), (320, 180));
    }

    #[test]
    fn hevc_uses_the_better_of_sdp_and_measured_level() {
        let level = |fmtp, verified| hevc_limits(fmtp, verified).max_blocks_per_second;
        assert_eq!(level("", None), 534_773_760);
        assert_eq!(level("level-id=93", None), 33_177_600);
        assert_eq!(
            level("profile-id=1; Level-ID = 120 ;tier-flag=0", None),
            66_846_720
        );
        assert_eq!(
            level("level-id=93;max-recv-level-id=156", None),
            1_069_547_520
        );
        assert_eq!(level("level-id=93", Some(153)), 534_773_760);
        assert_eq!(level("level-id=156", Some(93)), 1_069_547_520);
        assert_eq!(level("level-id=93", Some(12)), 33_177_600);
        assert_eq!(level("level-id=1;level-id=;=5;x", None), 16_588_800);
    }

    #[test]
    fn h264_level_and_profile_come_from_the_profile_level_id() {
        // SAFETY: constants of the linked framework.
        let cases = unsafe {
            [
                ("42e01f", kVTProfileLevel_H264_Baseline_3_1, 3600),
                ("42E034", kVTProfileLevel_H264_Baseline_5_2, 36_864),
                ("420021", kVTProfileLevel_H264_Baseline_AutoLevel, 5120),
                ("4d0028", kVTProfileLevel_H264_Main_4_0, 8192),
                ("4d003c", kVTProfileLevel_H264_Main_AutoLevel, 139_264),
                ("640033", kVTProfileLevel_H264_High_5_1, 36_864),
                ("64000a", kVTProfileLevel_H264_High_3_0, 1620),
                ("64003e", kVTProfileLevel_H264_High_AutoLevel, 139_264),
                ("580032", kVTProfileLevel_H264_Baseline_AutoLevel, 22_080),
                ("", kVTProfileLevel_H264_High_5_0, 22_080),
                ("é42e0", kVTProfileLevel_H264_High_5_0, 22_080),
                ("64zzzz", kVTProfileLevel_H264_High_5_0, 22_080),
                ("42zzzz", kVTProfileLevel_H264_Baseline_AutoLevel, 22_080),
            ]
        };
        for (id, profile, blocks) in cases {
            let (actual, limits) = h264_profile_and_limits(id);
            assert_eq!(
                (actual.0, limits.max_blocks_per_frame),
                (profile, blocks),
                "{id}"
            );
        }
    }
}
