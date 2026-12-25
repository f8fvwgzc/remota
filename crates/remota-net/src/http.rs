//! HTTP/1.1 message framing, free of any I/O.

use std::collections::HashMap;

use remota_core::http::HostResponse;

use crate::target;

/// The request does not follow the framing rules, and this is the status to answer with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramingError(pub u16);

pub const MALFORMED: FramingError = FramingError(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyLength {
    Known(u64),
    Chunked,
}

#[derive(Debug)]
pub struct RequestHead {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    /// Names are lowercase.
    pub headers: HashMap<String, String>,
    pub body: BodyLength,
}

impl RequestHead {
    /// Parses everything before the blank line that ends the headers.
    pub fn parse(data: &[u8]) -> Result<Self, FramingError> {
        let text = std::str::from_utf8(data).map_err(|_| MALFORMED)?;
        let mut lines = text.split("\r\n");
        let (method, target) = parse_request_line(lines.next().unwrap_or_default())?;
        let mut headers = HashMap::new();
        for line in lines {
            let (name, value) = parse_header(line)?;
            insert_header(&mut headers, name, value)?;
        }
        let body = body_length(&headers)?;
        let (path, query) = target::parse(target);
        Ok(Self {
            method: method.to_owned(),
            path,
            query,
            headers,
            body,
        })
    }

    pub fn expects_continue(&self) -> bool {
        self.method == "POST"
            && self
                .headers
                .get("expect")
                .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    }

    pub fn wants_close(&self) -> bool {
        self.headers.get("connection").is_some_and(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("close"))
        })
    }
}

/// Only CR LF pairs may end a line, so a stray CR or LF is never part of one.
fn has_stray_newline(line: &str) -> bool {
    line.contains(['\r', '\n'])
}

fn parse_request_line(line: &str) -> Result<(&str, &str), FramingError> {
    let (method, rest) = line.split_once(' ').ok_or(MALFORMED)?;
    let (target, version) = rest.split_once(' ').ok_or(MALFORMED)?;
    let valid = !method.is_empty()
        && target.starts_with('/')
        && version == "HTTP/1.1"
        && !has_stray_newline(line);
    if valid {
        Ok((method, target))
    } else {
        Err(MALFORMED)
    }
}

fn parse_header(line: &str) -> Result<(String, &str), FramingError> {
    let (name, value) = line.split_once(':').ok_or(MALFORMED)?;
    let valid =
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_graphic()) && !has_stray_newline(value);
    if !valid {
        return Err(MALFORMED);
    }
    Ok((name.to_ascii_lowercase(), value.trim_matches([' ', '\t'])))
}

fn insert_header(
    headers: &mut HashMap<String, String>,
    name: String,
    value: &str,
) -> Result<(), FramingError> {
    let Some(previous) = headers.get_mut(&name) else {
        headers.insert(name, value.to_owned());
        return Ok(());
    };
    match name.as_str() {
        "content-length" if previous == value => {}
        "content-length" | "host" | "transfer-encoding" => return Err(MALFORMED),
        _ => {
            previous.push_str(if name == "cookie" { "; " } else { ", " });
            previous.push_str(value);
        }
    }
    Ok(())
}

fn body_length(headers: &HashMap<String, String>) -> Result<BodyLength, FramingError> {
    match (
        headers.get("content-length"),
        headers.get("transfer-encoding"),
    ) {
        (None, None) => Ok(BodyLength::Known(0)),
        (None, Some(encoding)) if encoding.eq_ignore_ascii_case("chunked") => {
            Ok(BodyLength::Chunked)
        }
        (Some(length), None) => parse_size(length.as_bytes(), 10).map(BodyLength::Known),
        _ => Err(MALFORMED),
    }
}

/// Digits only, up to `i64::MAX`.
fn parse_size(digits: &[u8], radix: u32) -> Result<u64, FramingError> {
    let text = std::str::from_utf8(digits).map_err(|_| MALFORMED)?;
    if !text.chars().all(|c| c.is_digit(radix)) {
        return Err(MALFORMED);
    }
    let size = i64::from_str_radix(text, radix).map_err(|_| MALFORMED)?;
    u64::try_from(size).map_err(|_| MALFORMED)
}

/// Reads a chunk-size line, ignoring extensions.
pub fn parse_chunk_size(line: &[u8]) -> Result<u64, FramingError> {
    let mut size = line.split(|b| *b == b';').next().unwrap_or_default();
    while let [rest @ .., b' ' | b'\t'] = size {
        size = rest;
    }
    parse_size(size, 16)
}

/// The phrases `HTTPURLResponse.localizedString(forStatusCode:)` gives in English.
fn reason_phrase(status: u16) -> &'static str {
    match status {
        100 => "continue",
        200 => "no error",
        201 => "created",
        202 => "accepted",
        204 => "no content",
        302 => "found",
        304 => "not modified",
        400 => "bad request",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not found",
        405 => "method not allowed",
        408 => "request timed out",
        409 => "conflict",
        410 => "no longer exists",
        413 => "request too large",
        500 => "internal server error",
        501 => "unimplemented",
        502 => "bad gateway",
        503 => "service unavailable",
        504 => "gateway timed out",
        402..500 => "client error",
        505..600 => "server error",
        _ => "",
    }
}

/// Status line and headers. Line breaks inside names and values are dropped.
pub fn response_head(response: &HostResponse, close: bool) -> Vec<u8> {
    let status = response.status;
    let length = response
        .file
        .as_ref()
        .map_or(response.body.len() as u64, |file| file.len);
    let mut out = format!(
        "HTTP/1.1 {status} {}\r\ncontent-length: {length}\r\n",
        reason_phrase(status)
    )
    .into_bytes();
    if close {
        out.extend(b"connection: close\r\n");
    }
    let single_line = |text: &str| text.replace(['\r', '\n'], "");
    for (name, value) in &response.headers {
        let replaced = name.eq_ignore_ascii_case("content-length")
            || (close && name.eq_ignore_ascii_case("connection"));
        if !replaced {
            out.extend(format!("{}: {}\r\n", single_line(name), single_line(value)).into_bytes());
        }
    }
    out.extend(b"\r\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<RequestHead, FramingError> {
        RequestHead::parse(text.as_bytes())
    }

    #[test]
    fn headers_are_lowercased_trimmed_and_joined() {
        let head = parse(
            "POST /a%20b?x=1 HTTP/1.1\r\nHost:\t h \r\nCookie: a=1\r\ncookie: b=2\r\nX: 1\r\nx: 2\r\nExpect: 100-Continue\r\nConnection: keep-alive, Close",
        )
        .unwrap();
        assert_eq!((head.method.as_str(), head.path.as_str()), ("POST", "/a b"));
        assert_eq!(head.query["x"], "1");
        assert_eq!(head.headers["host"], "h");
        assert_eq!(head.headers["cookie"], "a=1; b=2");
        assert_eq!(head.headers["x"], "1, 2");
        assert!(head.expects_continue() && head.wants_close());
    }

    #[test]
    fn malformed_heads_are_refused() {
        for text in [
            "",
            "GET",
            "GET /",
            "GET / HTTP/1.0",
            "GET / HTTP/1.1 ",
            "GET  / HTTP/1.1",
            " / HTTP/1.1",
            "GET x HTTP/1.1",
            "GET http://h/ HTTP/1.1",
            "GET / HTTP/1.1\nHost: h",
            "GET / HTTP/1.1\r\nHost: a\rb",
            "GET / HTTP/1.1\r\nHost: a\r",
            "GET / HTTP/1.1\r\nHost",
            "GET / HTTP/1.1\r\n: x",
            "GET / HTTP/1.1\r\nHost : h",
            "GET / HTTP/1.1\r\n folded",
            "GET / HTTP/1.1\r\nHéader: x",
            "GET / HTTP/1.1\r\nHost: a\r\nHost: a",
            "GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2",
            "GET / HTTP/1.1\r\nContent-Length: 1\r\nTransfer-Encoding: chunked",
            "GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked",
            "GET / HTTP/1.1\r\nTransfer-Encoding: gzip",
            "GET / HTTP/1.1\r\nContent-Length:",
            "GET / HTTP/1.1\r\nContent-Length: -1",
            "GET / HTTP/1.1\r\nContent-Length: +1",
            "GET / HTTP/1.1\r\nContent-Length: 1, 1",
            "GET / HTTP/1.1\r\nContent-Length: 9223372036854775808",
        ] {
            assert_eq!(parse(text).unwrap_err(), MALFORMED, "{text:?}");
        }
        assert!(RequestHead::parse(b"GET / HTTP/1.1\r\nX: \xff").is_err());
    }

    #[test]
    fn body_lengths() {
        let length = |fields: &str| parse(&format!("GET / HTTP/1.1{fields}")).unwrap().body;
        assert_eq!(length(""), BodyLength::Known(0));
        assert_eq!(
            length("\r\nContent-Length: 7\r\nContent-Length: 7"),
            BodyLength::Known(7)
        );
        assert_eq!(
            length("\r\nTransfer-Encoding: Chunked"),
            BodyLength::Chunked
        );
    }

    #[test]
    fn chunk_sizes() {
        for (line, size) in [
            ("0", 0),
            ("aF", 175),
            ("10 \t;ext=1", 16),
            ("7fffffffffffffff", i64::MAX as u64),
        ] {
            assert_eq!(parse_chunk_size(line.as_bytes()), Ok(size), "{line}");
        }
        for line in [
            "",
            ";x",
            " 1",
            "+1",
            "-1",
            "0x1",
            "invalid",
            "8000000000000000",
            "1 1",
        ] {
            assert_eq!(
                parse_chunk_size(line.as_bytes()),
                Err(MALFORMED),
                "{line:?}"
            );
        }
    }

    #[test]
    fn response_heads_cannot_be_split_and_state_the_length_once() {
        let response = HostResponse::new(200, "text/plain", b"abc".to_vec())
            .with_header("X-Name", "a\r\nSet-Cookie: b")
            .with_header("Content-Length", "99")
            .with_header("Connection", "keep-alive");
        let head = String::from_utf8(response_head(&response, true)).unwrap();
        assert!(
            head.starts_with("HTTP/1.1 200 no error\r\ncontent-length: 3\r\nconnection: close\r\n")
        );
        assert!(head.contains("x-name: aSet-Cookie: b\r\n"));
        assert!(head.ends_with("\r\n\r\n"));
        assert_eq!(head.matches("content-length").count(), 1);
        assert_eq!(head.matches("connection").count(), 1);
    }
}
