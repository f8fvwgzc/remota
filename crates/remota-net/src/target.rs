//! Request targets and percent-encoding, matching what Foundation's `URLComponents` does.

use std::collections::HashMap;

fn is_path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!$&'()*+,-./:;=@_~".contains(&byte)
}

fn is_query_byte(byte: u8) -> bool {
    is_path_byte(byte) || byte == b'?'
}

fn escaped_byte(escape: &[u8]) -> Option<u8> {
    let digit = |byte: u8| char::from(byte).to_digit(16);
    match escape {
        [b'%', high, low, ..] => u8::try_from(digit(*high)? * 16 + digit(*low)?).ok(),
        _ => None,
    }
}

/// Whether `raw` holds only allowed bytes and complete escapes.
fn is_well_formed(raw: &str, allowed: fn(u8) -> bool) -> bool {
    let mut rest = raw.as_bytes();
    while let [first, tail @ ..] = rest {
        rest = match first {
            b'%' if escaped_byte(rest).is_some() => &rest[3..],
            b'%' => return false,
            byte if allowed(*byte) => tail,
            _ => return false,
        };
    }
    true
}

/// `None` when the decoded bytes are not UTF-8.
fn unescape(raw: &str) -> Option<String> {
    let mut rest = raw.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    while let [first, tail @ ..] = rest {
        rest = match escaped_byte(rest) {
            Some(byte) => {
                out.push(byte);
                &rest[3..]
            }
            None => {
                out.push(*first);
                tail
            }
        };
    }
    String::from_utf8(out).ok()
}

/// Splits a request target into its decoded path and query. A path or query that is not well
/// formed is taken literally, escapes included.
pub fn parse(target: &str) -> (String, HashMap<String, String>) {
    let target = target.split_once('#').map_or(target, |(before, _)| before);
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let decoder = |raw: &str, allowed| -> fn(&str) -> String {
        if is_well_formed(raw, allowed) {
            |part| unescape(part).unwrap_or_default()
        } else {
            str::to_owned
        }
    };
    let path = decoder(raw_path, is_path_byte)(raw_path);
    let decode = decoder(raw_query, is_query_byte);
    let query = raw_query
        .split('&')
        .filter(|_| !raw_query.is_empty())
        .map(|item| item.split_once('=').unwrap_or((item, "")))
        .map(|(name, value)| (decode(name), decode(value)))
        .collect();
    (path, query)
}

/// Escapes everything a URL path may not hold literally.
pub fn encode_path(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if is_path_byte(byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(target: &str, name: &str) -> Option<String> {
        parse(target).1.remove(name)
    }

    /// Expected values were printed by `URLComponents` on macOS 26.
    #[test]
    fn paths_decode_like_url_components() {
        for (target, path) in [
            ("/", "/"),
            ("/a%20b", "/a b"),
            ("/a b", "/a b"),
            ("/a b%20c", "/a b%20c"),
            ("/%2e%2e/Info.plist", "/../Info.plist"),
            ("/../Info.plist", "/../Info.plist"),
            ("/%zz", "/%zz"),
            ("/a%zz%20b", "/a%zz%20b"),
            ("/%", "/%"),
            ("/%f", "/%f"),
            ("/%FF", ""),
            ("/a%FF%20b", ""),
            ("/%E6%96%87", "/文"),
            ("/é%20b", "/é%20b"),
            ("/a%25zz", "/a%zz"),
            ("/a?x=%zz", "/a"),
            ("/a%20b?x=%zz", "/a b"),
            ("/a#frag?x=1", "/a"),
            ("/a%23b", "/a#b"),
            ("/a%3Fb?c", "/a?b"),
            ("//evil.com/x", "//evil.com/x"),
            ("/a%2f%2F", "/a//"),
            ("/a%5Cb", "/a\\b"),
        ] {
            assert_eq!(parse(target).0, path, "{target}");
        }
    }

    #[test]
    fn queries_decode_like_url_components() {
        for (target, name, value) in [
            ("/a?x=1&y=2", "y", "2"),
            ("/a?x=1&x=2", "x", "2"),
            ("/a?x", "x", ""),
            ("/a?=v", "", "v"),
            ("/a?x=%20+", "x", " +"),
            ("/a?x=%FF", "x", ""),
            ("/a?%FF=1", "", "1"),
            ("/a?tok%65n=ab", "token", "ab"),
            ("/a?x=1#frag", "x", "1"),
            ("/a?x=a=b", "x", "a=b"),
            ("/a?x=1?y=2", "x", "1?y=2"),
            ("/a?x=%20&y=%zz", "x", "%20"),
            ("/a?x=%20\"", "x", "%20\""),
            ("/a%zz?x=%20", "x", " "),
        ] {
            assert_eq!(query(target, name).as_deref(), Some(value), "{target}");
        }
        assert!(parse("/a?").1.is_empty());
        assert!(parse("/a#frag?x=1").1.is_empty());
    }

    #[test]
    fn encoding_keeps_only_path_characters() {
        assert_eq!(
            encode_path("文件 café.png"),
            "%E6%96%87%E4%BB%B6%20caf%C3%A9.png"
        );
        assert_eq!(encode_path("/a'(b)\"\\?#%"), "/a'(b)%22%5C%3F%23%25");
    }
}
