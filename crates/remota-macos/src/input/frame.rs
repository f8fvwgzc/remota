//! Binary input messages the viewer sends over the data channel. Little-endian.

/// A pointer position on the streamed picture: 0 to 65535 on both axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawPoint {
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputFrame {
    MouseMove {
        modifiers: u8,
        at: RawPoint,
        seq: u32,
    },
    MouseButton {
        down: bool,
        modifiers: u8,
        button: u8,
        at: RawPoint,
        seq: u32,
    },
    Wheel {
        modifiers: u8,
        pixels: bool,
        at: Option<RawPoint>,
        dx: f32,
        dy: f32,
    },
    Key {
        down: bool,
        modifiers: u8,
        repeat: bool,
        code: String,
    },
    Text(String),
    Magnify {
        phase: u8,
        at: Option<RawPoint>,
        amount: f32,
    },
}

impl InputFrame {
    /// `None` for unknown tags, wrong lengths, invalid UTF-8 and non-finite numbers.
    pub fn decode(data: &[u8]) -> Option<Self> {
        let (&tag, body) = data.split_first()?;
        match tag {
            0x01 => {
                let &[modifiers, x0, x1, y0, y1, ref seq @ ..] = body else {
                    return None;
                };
                let seq = u32::from_le_bytes(seq.try_into().ok()?);
                let at = raw_point([x0, x1, y0, y1]);
                Some(Self::MouseMove { modifiers, at, seq })
            }
            0x02 | 0x03 => {
                let &[modifiers, button, x0, x1, y0, y1, ref seq @ ..] = body else {
                    return None;
                };
                let seq = u32::from_le_bytes(seq.try_into().ok()?);
                let at = raw_point([x0, x1, y0, y1]);
                let down = tag == 0x02;
                Some(Self::MouseButton {
                    down,
                    modifiers,
                    button,
                    at,
                    seq,
                })
            }
            0x04 => {
                let &[
                    modifiers,
                    flags,
                    x0,
                    x1,
                    y0,
                    y1,
                    d0,
                    d1,
                    d2,
                    d3,
                    ref dy @ ..,
                ] = body
                else {
                    return None;
                };
                Some(Self::Wheel {
                    modifiers,
                    pixels: flags & 1 != 0,
                    at: (flags & 2 != 0).then(|| raw_point([x0, x1, y0, y1])),
                    dx: finite(&[d0, d1, d2, d3])?,
                    dy: finite(dy)?,
                })
            }
            0x05 | 0x06 => {
                let &[modifiers, repeat, len, ref code @ ..] = body else {
                    return None;
                };
                if len == 0 || code.len() != usize::from(len) {
                    return None;
                }
                Some(Self::Key {
                    down: tag == 0x05,
                    modifiers,
                    repeat: repeat != 0,
                    code: utf8(code)?,
                })
            }
            0x07 => {
                let &[l0, l1, ref text @ ..] = body else {
                    return None;
                };
                let len = usize::from(u16::from_le_bytes([l0, l1]));
                // Bytes after the text are allowed.
                let text = text.get(..len).filter(|text| !text.is_empty())?;
                Some(Self::Text(utf8(text)?))
            }
            0x08 => {
                let &[phase @ 0..=2, flags, x0, x1, y0, y1, ref amount @ ..] = body else {
                    return None;
                };
                Some(Self::Magnify {
                    phase,
                    at: (flags & 1 != 0).then(|| raw_point([x0, x1, y0, y1])),
                    amount: finite(amount)?,
                })
            }
            _ => None,
        }
    }
}

fn raw_point([x0, x1, y0, y1]: [u8; 4]) -> RawPoint {
    RawPoint {
        x: u16::from_le_bytes([x0, x1]),
        y: u16::from_le_bytes([y0, y1]),
    }
}

fn finite(bytes: &[u8]) -> Option<f32> {
    let value = f32::from_le_bytes(bytes.try_into().ok()?);
    value.is_finite().then_some(value)
}

/// Drops one leading byte order mark, as Foundation does.
fn utf8(bytes: &[u8]) -> Option<String> {
    let text = str::from_utf8(bytes).ok()?;
    Some(text.strip_prefix('\u{FEFF}').unwrap_or(text).to_owned())
}

/// Builders for the frames a viewer sends.
#[cfg(test)]
pub(super) mod build {
    pub fn mouse_move(modifiers: u8, x: u16, y: u16, seq: u32) -> Vec<u8> {
        let mut out = vec![0x01, modifiers];
        out.extend(x.to_le_bytes());
        out.extend(y.to_le_bytes());
        out.extend(seq.to_le_bytes());
        out
    }

    pub fn button(down: bool, modifiers: u8, button: u8, x: u16, y: u16, seq: u32) -> Vec<u8> {
        let mut out = vec![if down { 0x02 } else { 0x03 }, modifiers, button];
        out.extend(x.to_le_bytes());
        out.extend(y.to_le_bytes());
        out.extend(seq.to_le_bytes());
        out
    }

    /// `flags`: 1 for pixel units, 2 when the position counts.
    pub fn wheel(modifiers: u8, flags: u8, x: u16, y: u16, dx: f32, dy: f32) -> Vec<u8> {
        let mut out = vec![0x04, modifiers, flags];
        out.extend(x.to_le_bytes());
        out.extend(y.to_le_bytes());
        out.extend(dx.to_le_bytes());
        out.extend(dy.to_le_bytes());
        out
    }

    pub fn key(down: bool, modifiers: u8, repeat: bool, code: &str) -> Vec<u8> {
        let tag = if down { 0x05 } else { 0x06 };
        let mut out = vec![tag, modifiers, repeat.into(), code.len() as u8];
        out.extend(code.as_bytes());
        out
    }

    pub fn text(text: &str) -> Vec<u8> {
        let mut out = vec![0x07];
        out.extend((text.len() as u16).to_le_bytes());
        out.extend(text.as_bytes());
        out
    }

    pub fn magnify(phase: u8, position: Option<(u16, u16)>, amount: f32) -> Vec<u8> {
        let (x, y) = position.unwrap_or_default();
        let mut out = vec![0x08, phase, position.is_some().into()];
        out.extend(x.to_le_bytes());
        out.extend(y.to_le_bytes());
        out.extend(amount.to_le_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: u16, y: u16) -> RawPoint {
        RawPoint { x, y }
    }

    #[test]
    fn mouse_move() {
        let bytes = [0x01, 0x05, 0x00, 0x80, 0xFF, 0xFF, 0x04, 0x03, 0x02, 0x01];
        assert_eq!(
            InputFrame::decode(&bytes),
            Some(InputFrame::MouseMove {
                modifiers: 0x05,
                at: at(32768, 65535),
                seq: 0x0102_0304
            })
        );
    }

    #[test]
    fn mouse_down_and_up() {
        let down = [
            0x02, 0x08, 0x02, 0x00, 0x00, 0x00, 0x40, 0x2A, 0x00, 0x00, 0x00,
        ];
        assert_eq!(
            InputFrame::decode(&down),
            Some(InputFrame::MouseButton {
                down: true,
                modifiers: 0x08,
                button: 2,
                at: at(0, 16384),
                seq: 42
            })
        );
        let up = [
            0x03, 0x00, 0x00, 0x34, 0x12, 0x78, 0x56, 0x2B, 0x00, 0x00, 0x00,
        ];
        assert_eq!(
            InputFrame::decode(&up),
            Some(InputFrame::MouseButton {
                down: false,
                modifiers: 0,
                button: 0,
                at: at(0x1234, 0x5678),
                seq: 43
            })
        );
    }

    #[test]
    fn wheel_fractions_and_flags() {
        let mut frame = build::wheel(0x02, 3, 0x8000, 0x4000, -12.5, 3.25);
        assert_eq!(frame.len(), 15);
        assert_eq!(
            InputFrame::decode(&frame),
            Some(InputFrame::Wheel {
                modifiers: 0x02,
                pixels: true,
                at: Some(at(0x8000, 0x4000)),
                dx: -12.5,
                dy: 3.25
            })
        );
        frame[2] = 0;
        assert_eq!(
            InputFrame::decode(&frame),
            Some(InputFrame::Wheel {
                modifiers: 0x02,
                pixels: false,
                at: None,
                dx: -12.5,
                dy: 3.25
            })
        );
    }

    #[test]
    fn wheel_rejects_non_finite_numbers() {
        assert_eq!(
            InputFrame::decode(&build::wheel(0, 3, 0, 0, f32::NAN, 0.0)),
            None
        );
        assert_eq!(
            InputFrame::decode(&build::wheel(0, 3, 0, 0, 0.0, f32::INFINITY)),
            None
        );
    }

    #[test]
    fn key_down_and_up() {
        assert_eq!(
            InputFrame::decode(&build::key(true, 0x09, true, "KeyA")),
            Some(InputFrame::Key {
                down: true,
                modifiers: 0x09,
                repeat: true,
                code: "KeyA".into()
            })
        );
        assert_eq!(
            InputFrame::decode(&build::key(false, 0, false, "ShiftLeft")),
            Some(InputFrame::Key {
                down: false,
                modifiers: 0,
                repeat: false,
                code: "ShiftLeft".into()
            })
        );
    }

    #[test]
    fn invalid_frames_are_rejected() {
        let rejected: &[&[u8]] = &[
            b"",
            b"{\"type\":\"pointer\"}",
            b"request-keyframe",
            b"video-ready",
            // Unknown tags.
            &[0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[0x09, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            // Truncated and oversized fixed frames.
            &[0x01, 0, 0, 0, 0, 0, 0, 0, 0],
            &[0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[0x04, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0],
            &[0x04, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[0x04, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            // Key code length: zero, truncated, trailing garbage, invalid UTF-8.
            &[0x05, 0, 0, 0],
            &[0x05, 0, 0, 4, 0x4B, 0x65],
            &[0x05, 0, 0, 2, 0x4B, 0x65, 0x79],
            &[0x05, 0, 0, 2, 0xFF, 0xFE],
            // Text: truncated header, zero length, truncated body, invalid UTF-8.
            &[0x07],
            &[0x07, 0x01],
            &[0x07, 0x00, 0x00],
            &[0x07, 0x04, 0x00, 0x61, 0x62],
            &[0x07, 0x02, 0x00, 0xFF, 0xFE],
            // Magnify: wrong lengths, invalid phase, non-finite amounts.
            &[0x08, 0, 1, 0, 0, 0, 0, 0, 0, 0],
            &[0x08, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &build::magnify(3, Some((0, 0)), 0.1),
            &build::magnify(1, Some((0, 0)), f32::NAN),
            &build::magnify(1, Some((0, 0)), f32::INFINITY),
            br#"{"type":"pointer","action":"move","x":0.5,"y":0.5}"#,
            br#"{"type":"text","text":"abc"}"#,
        ];
        for bytes in rejected {
            assert_eq!(InputFrame::decode(bytes), None, "{bytes:02X?}");
        }
    }

    #[test]
    fn text_and_magnify() {
        let text = "Hi 世界 😀";
        let mut frame = build::text(text);
        assert_eq!(
            InputFrame::decode(&frame),
            Some(InputFrame::Text(text.into()))
        );
        frame.extend([0, 0]);
        assert_eq!(
            InputFrame::decode(&frame),
            Some(InputFrame::Text(text.into()))
        );

        assert_eq!(
            InputFrame::decode(&build::text("\u{FEFF}\u{FEFF}a")),
            Some(InputFrame::Text("\u{FEFF}a".into()))
        );

        let begin = build::magnify(0, Some((0x8000, 0x4000)), 0.0);
        assert_eq!(begin.len(), 11);
        assert_eq!(
            InputFrame::decode(&begin),
            Some(InputFrame::Magnify {
                phase: 0,
                at: Some(at(0x8000, 0x4000)),
                amount: 0.0
            })
        );
        assert_eq!(
            InputFrame::decode(&build::magnify(1, None, -0.25)),
            Some(InputFrame::Magnify {
                phase: 1,
                at: None,
                amount: -0.25
            })
        );
    }
}
