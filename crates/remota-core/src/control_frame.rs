//! Binary messages the host sends to the viewer over the data channel. Little-endian.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardFileRecord {
    pub size: u64,
    pub token: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlFrame {
    CursorEmbedded(bool),
    CursorShape(String),
    ClipboardText {
        fetch: bool,
        text: String,
    },
    ClipboardFiles(Vec<ClipboardFileRecord>),
    SasResult(bool),
    ClipboardRich,
    HostUpdate {
        state_code: u8,
        progress_pct: u8,
        available: String,
        error: String,
        notes: String,
    },
}

pub const MAX_CLIPBOARD_FILE_RECORDS: usize = 32;
/// `progress_pct` when the progress is not known.
pub const PROGRESS_UNKNOWN: u8 = 255;

const UPDATE_STATES: [&str; 7] = [
    "idle",
    "checking",
    "available",
    "downloading",
    "verifying",
    "installing",
    "error",
];

fn push_u16_string(out: &mut Vec<u8>, text: &str) -> Option<()> {
    out.extend(u16::try_from(text.len()).ok()?.to_le_bytes());
    out.extend(text.as_bytes());
    Some(())
}

pub fn encode_cursor_embedded(embedded: bool) -> Vec<u8> {
    vec![0x10, embedded.into()]
}

pub fn encode_cursor_shape(shape: &str) -> Vec<u8> {
    let bytes = &shape.as_bytes()[..shape.len().min(usize::from(u8::MAX))];
    let mut out = vec![0x11, bytes.len() as u8];
    out.extend(bytes);
    out
}

pub fn encode_clipboard_text(text: &str) -> Vec<u8> {
    let mut out = vec![0x12, 0x00];
    out.extend((text.len() as u32).to_le_bytes());
    out.extend(text.as_bytes());
    out
}

/// Tells the viewer the text is too large to push and must be fetched over HTTP.
pub fn encode_clipboard_text_fetch() -> Vec<u8> {
    vec![0x12, 0x01, 0, 0, 0, 0]
}

/// Keeps the first 32 files. `None` when nothing can be encoded.
pub fn encode_clipboard_files(files: &[ClipboardFileRecord]) -> Option<Vec<u8>> {
    let fits = |s: &str| s.len() <= usize::from(u16::MAX);
    let records: Vec<_> = files
        .iter()
        .filter(|f| fits(&f.token) && fits(&f.name))
        .take(MAX_CLIPBOARD_FILE_RECORDS)
        .collect();
    if records.is_empty() {
        return None;
    }
    let mut out = vec![0x13];
    out.extend((records.len() as u16).to_le_bytes());
    for record in records {
        out.extend(record.size.to_le_bytes());
        push_u16_string(&mut out, &record.token)?;
        push_u16_string(&mut out, &record.name)?;
    }
    Some(out)
}

pub fn encode_sas_result(ok: bool) -> Vec<u8> {
    vec![0x14, ok.into()]
}

pub fn encode_clipboard_rich() -> Vec<u8> {
    vec![0x15]
}

pub fn encode_host_update(
    state_code: u8,
    progress_pct: u8,
    available: &str,
    error: &str,
    notes: &str,
) -> Option<Vec<u8>> {
    if !valid_update(state_code, progress_pct) {
        return None;
    }
    let mut out = vec![0x16, state_code, progress_pct];
    for text in [available, error, notes] {
        push_u16_string(&mut out, text)?;
    }
    Some(out)
}

/// Encodes the `update` object of `GET /api/status`.
pub fn encode_host_update_payload(payload: &Value) -> Option<Vec<u8>> {
    let state = payload.get("state")?.as_str()?;
    let code = UPDATE_STATES.iter().position(|s| *s == state)? as u8;
    let progress = payload
        .get("progress")
        .and_then(Value::as_f64)
        .map_or(PROGRESS_UNKNOWN, |p| {
            (p * 100.0).round().clamp(0.0, 100.0) as u8
        });
    let text = |key| payload.get(key).and_then(Value::as_str).unwrap_or_default();
    encode_host_update(
        code,
        progress,
        text("available"),
        text("error"),
        text("notes"),
    )
}

fn valid_update(state_code: u8, progress_pct: u8) -> bool {
    usize::from(state_code) < UPDATE_STATES.len()
        && (progress_pct <= 100 || progress_pct == PROGRESS_UNKNOWN)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(len)?;
        self.0 = tail;
        Some(head)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u8(&mut self) -> Option<u8> {
        self.array::<1>().map(|[b]| b)
    }

    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    fn text(&mut self, len: usize) -> Option<String> {
        std::str::from_utf8(self.take(len)?).ok().map(str::to_owned)
    }

    fn text16(&mut self) -> Option<String> {
        let len = self.u16()?;
        self.text(len.into())
    }
}

/// `None` for unknown, truncated or non-UTF-8 frames. Trailing bytes are ignored.
pub fn decode(data: &[u8]) -> Option<ControlFrame> {
    let mut r = Reader(data);
    Some(match r.u8()? {
        0x10 => ControlFrame::CursorEmbedded(r.u8()? != 0),
        0x11 => {
            let len = r.u8()?;
            ControlFrame::CursorShape(r.text(len.into())?)
        }
        0x12 => {
            let flags = r.u8()?;
            let len = u32::from_le_bytes(r.array()?);
            if flags & 1 != 0 {
                ControlFrame::ClipboardText {
                    fetch: true,
                    text: String::new(),
                }
            } else {
                ControlFrame::ClipboardText {
                    fetch: false,
                    text: r.text(usize::try_from(len).ok()?)?,
                }
            }
        }
        0x13 => {
            let count = usize::from(r.u16()?).min(MAX_CLIPBOARD_FILE_RECORDS);
            let files = (0..count)
                .map(|_| {
                    let size = u64::from_le_bytes(r.array()?);
                    Some(ClipboardFileRecord {
                        size,
                        token: r.text16()?,
                        name: r.text16()?,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            if files.is_empty() {
                return None;
            }
            ControlFrame::ClipboardFiles(files)
        }
        0x14 => ControlFrame::SasResult(r.u8()? != 0),
        0x15 => ControlFrame::ClipboardRich,
        0x16 => {
            let (state_code, progress_pct) = (r.u8()?, r.u8()?);
            if !valid_update(state_code, progress_pct) {
                return None;
            }
            ControlFrame::HostUpdate {
                state_code,
                progress_pct,
                available: r.text16()?,
                error: r.text16()?,
                notes: r.text16()?,
            }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn assert_truncated_fails(frame: &[u8]) {
        for len in 0..frame.len() {
            assert_eq!(
                decode(&frame[..len]),
                None,
                "length {len} of {}",
                frame.len()
            );
        }
    }

    #[test]
    fn cursor_frames() {
        assert_eq!(encode_cursor_embedded(true), [0x10, 1]);
        assert_eq!(
            decode(&encode_cursor_embedded(false)),
            Some(ControlFrame::CursorEmbedded(false))
        );
        let shape = encode_cursor_shape("pointer");
        assert_eq!(shape, [&[0x11, 7][..], b"pointer"].concat());
        assert_eq!(
            decode(&shape),
            Some(ControlFrame::CursorShape("pointer".into()))
        );
        assert_truncated_fails(&shape);
        assert_eq!(decode(&[0x11, 2, 0xFF, 0xFE]), None);
    }

    #[test]
    fn clipboard_text_frames() {
        let text = "Hello 世界 😀";
        let frame = encode_clipboard_text(text);
        assert_eq!(frame[2..6], (text.len() as u32).to_le_bytes());
        assert_eq!(
            decode(&frame),
            Some(ControlFrame::ClipboardText {
                fetch: false,
                text: text.into()
            })
        );
        assert_truncated_fails(&frame);
        assert_eq!(decode(&[0x12, 0, 2, 0, 0, 0, 0xFF, 0xFE]), None);
        let fetch = encode_clipboard_text_fetch();
        assert_eq!(
            decode(&fetch),
            Some(ControlFrame::ClipboardText {
                fetch: true,
                text: String::new()
            })
        );
        assert_truncated_fails(&fetch);
    }

    #[test]
    fn clipboard_file_frames() {
        assert_eq!(encode_clipboard_files(&[]), None);
        let record = |size, token: &str, name: &str| ClipboardFileRecord {
            size,
            token: token.into(),
            name: name.into(),
        };
        let files = vec![
            record(0x1_2345_6789, "tok-1", "报告.pdf"),
            record(42, "tok-2", "two.bin"),
        ];
        let frame = encode_clipboard_files(&files).unwrap();
        assert_eq!(frame[..3], [0x13, 2, 0]);
        assert_truncated_fails(&frame);
        assert_eq!(decode(&frame), Some(ControlFrame::ClipboardFiles(files)));
        assert_eq!(decode(&[0x13, 0, 0]), None);

        let many: Vec<_> = (0..40)
            .map(|i| record(i + 1, "t", &format!("f{i}.txt")))
            .collect();
        let Some(ControlFrame::ClipboardFiles(kept)) =
            decode(&encode_clipboard_files(&many).unwrap())
        else {
            panic!("expected files");
        };
        assert_eq!((kept.len(), kept[31].name.as_str()), (32, "f31.txt"));
    }

    #[test]
    fn single_byte_frames() {
        assert_eq!(
            decode(&encode_sas_result(true)),
            Some(ControlFrame::SasResult(true))
        );
        assert_eq!(
            decode(&encode_clipboard_rich()),
            Some(ControlFrame::ClipboardRich)
        );
    }

    #[test]
    fn host_update_frames() {
        for (code, state) in UPDATE_STATES.iter().enumerate() {
            let payload = json!({
                "state": state, "progress": 0.67, "available": "2.5.0", "error": "", "notes": "Bug fixes",
            });
            let frame = encode_host_update_payload(&payload).unwrap();
            assert_eq!(frame[..3], [0x16, code as u8, 67]);
            assert_truncated_fails(&frame);
        }
        let unknown = encode_host_update_payload(&json!({ "state": "idle" })).unwrap();
        assert_eq!(unknown[2], PROGRESS_UNKNOWN);
        assert_eq!(
            encode_host_update_payload(&json!({ "state": "nope" })),
            None
        );
        assert_eq!(encode_host_update(7, 0, "", "", ""), None);
        assert_eq!(decode(&[0x16, 7, 0xFF, 0, 0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn unknown_frames_are_ignored() {
        for bad in [
            &[][..],
            &[0x0F, 1],
            &[0x17, 1],
            b"{\"type\":\"cursor-shape\"}",
        ] {
            assert_eq!(decode(bad), None);
        }
    }
}
