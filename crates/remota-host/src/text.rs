//! Text comparisons and checks for values that come from other devices.

use std::cmp::Ordering;
use std::ops::RangeInclusive;

/// Orders names much like Finder: ignoring case, with runs of digits compared as numbers. Unlike
/// Finder it puts accented letters after `z`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a, b);
    loop {
        let (Some(p), Some(q)) = (x.chars().next(), y.chars().next()) else {
            return x.len().cmp(&y.len()).then_with(|| a.cmp(b));
        };
        let order = if p.is_ascii_digit() && q.is_ascii_digit() {
            let (m, n) = (take_digits(&mut x), take_digits(&mut y));
            m.len().cmp(&n.len()).then_with(|| m.cmp(n))
        } else {
            x = &x[p.len_utf8()..];
            y = &y[q.len_utf8()..];
            p.to_lowercase().cmp(q.to_lowercase())
        };
        if order.is_ne() {
            return order;
        }
    }
}

/// Splits the leading digits off `text` and returns them without leading zeros.
fn take_digits<'a>(text: &mut &'a str) -> &'a str {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, rest) = text.split_at(end);
    *text = rest;
    digits.trim_start_matches('0')
}

/// Whether `raw` is an RFC 3339 time from 2000 on. Tailscale writes year 1 for "never seen".
pub fn is_rfc3339(raw: &str) -> bool {
    let b = raw.as_bytes();
    if b.len() < 20
        || (b[4], b[7], b[13], b[16]) != (b'-', b'-', b':', b':')
        || !matches!(b[10], b'T' | b't' | b' ')
    {
        return false;
    }
    let date_and_time = [(0, 4, 2000..=9999), (5, 2, 1..=12), (8, 2, 1..=31)]
        .into_iter()
        .chain([(11, 2, 0..=23), (14, 2, 0..=59), (17, 2, 0..=60)])
        .all(|(at, len, range)| number_in(&b[at..at + len], range));
    date_and_time && is_utc_offset(skip_fraction(&b[19..]))
}

fn number_in(digits: &[u8], range: RangeInclusive<u32>) -> bool {
    digits.iter().all(u8::is_ascii_digit)
        && range.contains(&digits.iter().fold(0, |n, d| n * 10 + u32::from(d - b'0')))
}

fn skip_fraction(rest: &[u8]) -> &[u8] {
    match rest.strip_prefix(b".") {
        Some(fraction) => {
            let end = fraction
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(fraction.len());
            &fraction[end..]
        }
        None => rest,
    }
}

fn is_utc_offset(rest: &[u8]) -> bool {
    match rest {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => [h1, h2, m1, m2].into_iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_naturally() {
        let mut names = vec![
            "mac10", "Studio", "Mac 2", "mac2", "Mac9", "air", "Éclair", "mac",
        ];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            [
                "air", "mac", "Mac 2", "mac2", "Mac9", "mac10", "Studio", "Éclair"
            ]
        );
        assert_eq!(natural_cmp("a", "a"), Ordering::Equal);
        assert_ne!(
            natural_cmp("A", "a"),
            Ordering::Equal,
            "ties are broken, so the order is stable"
        );
    }

    #[test]
    fn times_are_checked_strictly() {
        for good in [
            "2026-07-20T10:15:30Z",
            "2026-07-20t10:15:30.123456789z",
            "2026-07-20 10:15:30+08:00",
            "2026-07-20T10:15:60.-05:30",
        ] {
            assert!(is_rfc3339(good), "{good}");
        }
        for bad in [
            "",
            "0001-01-01T00:00:00Z",
            "2026-13-20T10:15:30Z",
            "2026-07-20T24:15:30Z",
            "2026-07-20T10:15:30",
            "2026-07-20T10:15:30Zjunk",
            "2026-07-20T10:15:30+0800",
            "2026/07/20T10:15:30Z",
            "20é6-07-20T10:15:30Z",
            "2026-07-20T10:15:30.",
        ] {
            assert!(!is_rfc3339(bad), "{bad}");
        }
    }
}
