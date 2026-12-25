//! Which name to show for a peer, how to order names, and Tailscale's timestamps.

use std::cmp::Ordering;

use objc2::rc::autoreleasepool;
use objc2_foundation::NSString;

/// Mirrors Tailscale's `dnsname.SanitizeHostname`, which derives a DNS label from a computer name.
/// <https://github.com/tailscale/tailscale/blob/main/util/dnsname/dnsname.go>
fn sanitize_hostname(hostname: &str) -> String {
    let mut name = hostname;
    for suffix in [".local", ".localdomain", ".lan"] {
        name = name.strip_suffix(suffix).unwrap_or(name);
    }
    let bytes = &name.as_bytes()[..name.len().min(63)];
    let Some(start) = bytes.iter().position(u8::is_ascii_alphanumeric) else {
        return String::new();
    };
    let end = bytes
        .iter()
        .rposition(u8::is_ascii_alphanumeric)
        .unwrap_or(start);
    bytes[start..=end]
        .iter()
        .filter_map(|b| match b {
            b' ' | b'.' | b'@' | b'_' | b'-' => Some('-'),
            b if b.is_ascii_alphanumeric() => Some(char::from(b.to_ascii_lowercase())),
            _ => None,
        })
        .collect()
}

fn first_dns_label(dns_name: &str) -> String {
    let name = dns_name.trim().trim_matches('.');
    name.split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn is_displayable(name: &str) -> bool {
    !name.bytes().any(|b| b < 0x20 || b == 0x7F) && name.bytes().any(|b| b != b' ')
}

/// Tailscale appends `-1`, `-2`… when two devices would share a label.
fn label_matches(dns_label: &str, name: &str) -> bool {
    let sanitized = sanitize_hostname(name);
    if dns_label.is_empty() || sanitized.is_empty() {
        return false;
    }
    dns_label.strip_prefix(&sanitized).is_some_and(|rest| {
        let number = rest.strip_prefix('-').unwrap_or_default();
        rest.is_empty() || (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// The device's own name when it fits its tailnet name; otherwise the tailnet label, which is what
/// the user sees after renaming a device in the Tailscale console.
pub fn peer_display_name(
    host_name: &str,
    dns_name: &str,
    tailscale_host_name: Option<&str>,
) -> String {
    let label = first_dns_label(dns_name);
    let fallback = tailscale_host_name
        .filter(|name| is_displayable(name))
        .unwrap_or_default();
    let candidate = if is_displayable(host_name) {
        host_name
    } else {
        fallback
    };
    if label.is_empty() {
        return if candidate.is_empty() {
            dns_name
        } else {
            candidate
        }
        .to_owned();
    }
    let fits = !candidate.is_empty()
        && (label_matches(&label, candidate) || label_matches(&label, fallback));
    if fits { candidate.to_owned() } else { label }
}

/// Orders names the way Finder does: by language rules, ignoring case, numbers by value.
pub fn compare_names(a: &str, b: &str) -> Ordering {
    autoreleasepool(|_| {
        NSString::from_str(a)
            .localizedStandardCompare(&NSString::from_str(b))
            .into()
    })
}

/// Unlike the standard library's sort, stays well defined even if `less` is inconsistent, which
/// names chosen by other devices must not be able to turn into a panic.
pub(crate) fn insertion_sort_by<T>(items: &mut [T], less: impl Fn(&T, &T) -> bool) {
    for end in 1..items.len() {
        let mut at = end;
        while at > 0 && less(&items[at], &items[at - 1]) {
            items.swap(at, at - 1);
            at -= 1;
        }
    }
}

/// Lowercases character by character, without the word-final sigma rule.
pub(crate) fn lowercase(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// Seconds since the Unix epoch for an RFC 3339 time from the year 2000 on.
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let number = |at: usize, len: usize| {
        let digits = bytes.get(at..at + len)?;
        let value = |sum: i64, b: &u8| b.is_ascii_digit().then(|| sum * 10 + i64::from(b - b'0'));
        digits.iter().try_fold(0, value)
    };
    let within =
        |at, range: std::ops::RangeInclusive<i64>| number(at, 2).filter(|n| range.contains(n));
    let is = |at: usize, expected: &[u8]| bytes.get(at).is_some_and(|b| expected.contains(b));
    if !(is(4, b"-") && is(7, b"-") && is(10, b"Tt ") && is(13, b":") && is(16, b":")) {
        return None;
    }
    let year = number(0, 4).filter(|year| *year >= 2000)?;
    let days = days_from_civil(year, within(5, 1..=12)?) + within(8, 1..=31)? - 1;
    let seconds = within(11, 0..=23)? * 3600 + within(14, 0..=59)? * 60 + within(17, 0..=60)?;

    let mut zone = bytes.get(19..)?;
    if let Some(fraction) = zone.strip_prefix(b".") {
        let digits = fraction.iter().take_while(|b| b.is_ascii_digit()).count();
        zone = &fraction[digits..];
    }
    let zone_at = bytes.len() - zone.len();
    let offset = match zone {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let offset = number(zone_at + 1, 2)? * 3600 + number(zone_at + 4, 2)? * 60;
            if *sign == b'+' { offset } else { -offset }
        }
        _ => return None,
    };
    Some(days * 86_400 + seconds - offset)
}

/// Days from 1970-01-01 to the first of the month (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5;
    era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostnames_are_sanitized_like_tailscale_does() {
        for (name, expected) in [
            ("Mac Studio", "mac-studio"),
            ("Amy's Mac.local", "amys-mac"),
            ("host.localdomain", "host"),
            ("--a_b@c--", "a-b-c"),
            ("日本", ""),
            ("", ""),
            ("X", "x"),
        ] {
            assert_eq!(sanitize_hostname(name), expected, "{name}");
        }
        assert_eq!(sanitize_hostname(&"a".repeat(80)).len(), 63);
    }

    #[test]
    fn display_name_prefers_a_matching_host_name() {
        for (host, dns, tailscale, expected) in [
            ("Mac Studio", "mac-studio.tail1.ts.net.", None, "Mac Studio"),
            (
                "Mac Studio",
                "mac-studio-2.tail1.ts.net.",
                None,
                "Mac Studio",
            ),
            (
                "Mac Studio",
                "mac-studio-x.tail1.ts.net.",
                None,
                "mac-studio-x",
            ),
            ("Mac Studio", "renamed.tail1.ts.net.", None, "renamed"),
            (
                "Mac Studio",
                "studio.tail1.ts.net.",
                Some("Studio"),
                "Mac Studio",
            ),
            ("", "studio.tail1.ts.net.", Some("Studio"), "Studio"),
            ("bad\nname", "studio.tail1.ts.net.", None, "studio"),
            ("Mac", "", None, "Mac"),
            ("", "...", None, "..."),
        ] {
            assert_eq!(
                peer_display_name(host, dns, tailscale),
                expected,
                "{host} {dns}"
            );
        }
    }

    #[test]
    fn names_sort_like_finder() {
        let mut names = ["Mac 10", "mac 2", "Älpha", "beta", "Zeta"];
        insertion_sort_by(&mut names, |a, b| compare_names(a, b).is_lt());
        assert_eq!(names, ["Älpha", "beta", "mac 2", "Mac 10", "Zeta"]);
        insertion_sort_by(&mut names, |_, _| true);
        insertion_sort_by(&mut [0u8; 0], |_, _| true);
    }

    #[test]
    fn timestamps_are_strict() {
        for (text, expected) in [
            ("2000-01-01T00:00:00Z", Some(946_684_800)),
            ("2024-02-29T12:34:56.789123Z", Some(1_709_210_096)),
            ("2024-02-29t12:34:56z", Some(1_709_210_096)),
            ("2024-02-29 12:34:56+05:30", Some(1_709_190_296)),
            ("2024-02-29T12:34:56-08:00", Some(1_709_238_896)),
            ("2023-02-31T00:00:00Z", Some(1_677_801_600)),
            ("0001-01-01T00:00:00Z", None),
            ("2024-13-01T00:00:00Z", None),
            ("2024-01-01T24:00:00Z", None),
            ("2024-01-01T00:00:00", None),
            ("2024-01-01T00:00:00Zx", None),
            ("2024-01-01T00:00:00+0530", None),
            ("", None),
        ] {
            assert_eq!(parse_rfc3339(text), expected, "{text}");
        }
    }
}
