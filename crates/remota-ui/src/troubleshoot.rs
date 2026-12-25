//! The "Copy for AI" text: what went wrong, on which system, with access codes removed.

use objc2_foundation::NSProcessInfo;
use remota_core::brand::{APP_NAME, VERSION};

use crate::lang;

/// What an assistant needs to know about the program.
const ABOUT: &str = "a remote desktop ported from https://github.com/LewisOrton/tailremote";

/// What the tailnet side reports while Tailscale is running but not connected yet.
pub const RECONNECTING_ERROR: &str = "Tailscale is reconnecting...";
/// What the tailnet side reports when Tailscale runs without a network interface.
pub const TUN_REQUIRED_ERROR: &str = "Tailscale userspace networking (TUN=false) is not supported. Enable Tailscale TUN mode (or use Tailscale.app), or use Direct Network.";
/// How errors begin that keep the whole app from working. The rest of the text says what to do.
pub const STARTUP_ERROR: &str = "Remota could not start: ";
/// Where a tailnet owner turns on HTTPS certificates. Errors about it contain this address.
pub(crate) const HTTPS_CONSOLE: &str = "login.tailscale.com/admin/dns";

/// True for errors that already tell the user what to do, so an AI prompt would add nothing.
pub(crate) fn is_simple_prerequisite(error: &str) -> bool {
    error.contains(HTTPS_CONSOLE)
        || error.starts_with(STARTUP_ERROR)
        || [
            "Connect Tailscale to continue.",
            "Connect to Tailscale.",
            RECONNECTING_ERROR,
        ]
        .contains(&error)
}

/// Replaces the value of every `token=…` with `<redacted>`.
fn redact(text: &str) -> String {
    const NEEDLE: &str = "token=";
    let ends_value = |c: char| c.is_whitespace() || "&'\"`,;)]".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.to_ascii_lowercase().find(NEEDLE) {
        let (before, found) = rest.split_at(start);
        let (name, value) = found.split_at(NEEDLE.len());
        let after = &value[value.find(ends_value).unwrap_or(value.len())..];
        // `before` is empty right after a value, which ends at a non-word character.
        let whole_word = !before.ends_with(|c: char| c.is_alphanumeric() || c == '_');
        out.push_str(before);
        if whole_word && after.len() < value.len() {
            out.push_str("token=<redacted>");
            rest = after;
        } else {
            out.push_str(name);
            rest = value;
        }
    }
    out + rest
}

fn platform() -> String {
    let version = NSProcessInfo::processInfo().operatingSystemVersion();
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    format!(
        "macOS {}.{}.{} ({arch})",
        version.majorVersion, version.minorVersion, version.patchVersion
    )
}

pub(crate) fn prompt(context: &str, error: &str, status: &str) -> String {
    build_prompt(
        [context, error, status],
        &lang::resolved_code(),
        &platform(),
        VERSION,
    )
}

fn build_prompt(details: [&str; 3], code: &str, platform: &str, version: &str) -> String {
    let [context, error, status] = details.map(redact);
    if code.starts_with("zh-") {
        return format!(
            "排查 {APP_NAME} ({ABOUT}) 的以下问题：\n平台: {platform}\n版本: {version}\n场景: {context}\n错误: {error}\n状态: {status}"
        );
    }
    format!(
        "Troubleshoot this issue with {APP_NAME} ({ABOUT}):\nPlatform: {platform}\nVersion: {version}\nContext: {context}\nError: {error}\nStatus: {status}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_is_localised_and_redacted() {
        let zh = build_prompt(
            [
                "Direct Network",
                "bind failed for http://192.168.1.2:7444/?token=secret123&foo=bar",
                "token=anotherSecret port=7444",
            ],
            "zh-Hans",
            "macOS 15.4.0 (arm64)",
            "1.2.3",
        );
        assert!(zh.starts_with("排查 Remota (a remote desktop ported from https://github.com/LewisOrton/tailremote) 的以下问题："));
        for part in [
            "平台: macOS 15.4.0 (arm64)",
            "版本: 1.2.3",
            "token=<redacted>&foo=bar",
            "token=<redacted> port=7444",
        ] {
            assert!(zh.contains(part), "{part}");
        }
        assert!(!zh.contains("secret123") && !zh.contains("anotherSecret"));

        let en = build_prompt(
            ["Tailscale host setup", "exit code 127", "offline"],
            "en",
            "macOS 15.4.0 (arm64)",
            "1.2.3",
        );
        assert_eq!(
            en,
            "Troubleshoot this issue with Remota (a remote desktop ported from https://github.com/LewisOrton/tailremote):\nPlatform: macOS 15.4.0 (arm64)\nVersion: 1.2.3\nContext: Tailscale host setup\nError: exit code 127\nStatus: offline"
        );
    }

    #[test]
    fn only_whole_token_parameters_are_redacted() {
        for (text, expected) in [
            ("TOKEN=Abc", "token=<redacted>"),
            ("(token=a, token=b)", "(token=<redacted>, token=<redacted>)"),
            (
                "\"token=a\" é token=ü;",
                "\"token=<redacted>\" é token=<redacted>;",
            ),
            ("mytoken=a", "mytoken=a"),
            ("token= a", "token= a"),
            ("token=", "token="),
            ("token=token=a b", "token=<redacted> b"),
            ("no secrets", "no secrets"),
            ("", ""),
        ] {
            assert_eq!(redact(text), expected, "{text}");
        }
    }

    #[test]
    fn prerequisites_need_no_ai_prompt() {
        for error in [
            "Enable HTTPS at https://login.tailscale.com/admin/dns first",
            "Connect Tailscale to continue.",
            "Connect to Tailscale.",
            RECONNECTING_ERROR,
            "Remota could not start: another program uses port 17581.",
        ] {
            assert!(is_simple_prerequisite(error), "{error}");
        }
        for error in [TUN_REQUIRED_ERROR, "exit code 127", ""] {
            assert!(!is_simple_prerequisite(error), "{error}");
        }
    }

    #[test]
    fn platform_names_the_system() {
        assert!(platform().starts_with("macOS ") && platform().ends_with(')'));
    }
}
