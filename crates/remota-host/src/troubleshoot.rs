//! The "Copy for AI" prompt, and what this computer calls itself in it.

use remota_core::brand;

/// Where the command line sends people for help.
pub const GUIDE: &str = "README.md in Remota.app/Contents/Resources";
/// What an assistant needs to know about the program.
const ABOUT: &str = "a remote desktop ported from https://github.com/LewisOrton/tailremote";

/// Hides the value of every `token=` parameter.
pub fn redact(text: &str) -> String {
    const KEY: &str = "token=";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = find_ignoring_case(rest, KEY) {
        let (before, from_key) = rest.split_at(at);
        let value = &from_key[KEY.len()..];
        let end = value.find(ends_token).unwrap_or(value.len());
        let part_of_word = before
            .chars()
            .next_back()
            .or_else(|| out.chars().next_back())
            .is_some_and(is_word_char);
        out.push_str(before);
        if part_of_word || end == 0 {
            out.push_str(&from_key[..KEY.len()]);
            rest = value;
        } else {
            out.push_str("token=<redacted>");
            rest = &value[end..];
        }
    }
    out.push_str(rest);
    out
}

/// `needle` must be ASCII, which makes every match start and end on a character boundary.
fn find_ignoring_case(text: &str, needle: &str) -> Option<usize> {
    text.as_bytes()
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn ends_token(c: char) -> bool {
    c.is_whitespace() || matches!(c, '&' | '\'' | '"' | '`' | ',' | ';' | ')' | ']')
}

/// Such as `macOS 15.4.0 (arm64)`.
pub fn platform_description() -> String {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    match os_version() {
        Some(version) => format!("{} {version} ({arch})", os_name()),
        None => format!("{} ({arch})", os_name()),
    }
}

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    }
}

#[cfg(target_os = "macos")]
fn os_version() -> Option<String> {
    let mut buffer = [0u8; 32];
    let mut len = buffer.len();
    // SAFETY: the name is NUL-terminated and `buffer` is writable for `len` bytes.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let text = std::str::from_utf8(buffer.get(..len)?)
        .ok()?
        .trim_end_matches('\0');
    (status == 0 && !text.is_empty()).then(|| pad_version(text))
}

#[cfg(not(target_os = "macos"))]
fn os_version() -> Option<String> {
    None
}

/// macOS leaves out a patch number of zero.
#[cfg(target_os = "macos")]
fn pad_version(version: &str) -> String {
    let mut parts: Vec<_> = version.split('.').collect();
    while parts.len() < 3 {
        parts.push("0");
    }
    parts.join(".")
}

#[derive(Debug, Clone, Copy)]
pub struct Problem<'a> {
    pub context: &'a str,
    pub error: &'a str,
    pub status: &'a str,
}

/// A prompt for an AI assistant, in Chinese for the two Chinese interface languages.
pub fn build_prompt(problem: Problem<'_>, lang_code: &str) -> String {
    prompt_for(problem, lang_code, &platform_description(), brand::VERSION)
}

fn prompt_for(problem: Problem<'_>, lang_code: &str, platform: &str, version: &str) -> String {
    let [context, error, status] = [problem.context, problem.error, problem.status].map(redact);
    if matches!(lang_code, "zh-Hans" | "zh-Hant") {
        format!(
            "排查 Remota ({ABOUT}) 的以下问题：\n平台: {platform}\n版本: {version}\n场景: {context}\n错误: {error}\n状态: {status}"
        )
    } else {
        format!(
            "Troubleshoot this issue with Remota ({ABOUT}):\nPlatform: {platform}\nVersion: {version}\nContext: {context}\nError: {error}\nStatus: {status}"
        )
    }
}

/// Whether an error only asks for a step the user can take in Tailscale: installing it, signing in
/// or turning on HTTPS.
pub fn is_simple_tailscale_prerequisite(error: &str) -> bool {
    error.contains("login.tailscale.com/admin/dns")
        || matches!(
            error,
            "Connect Tailscale to continue."
                | "Connect to Tailscale."
                | "Tailscale is reconnecting..."
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLATFORM: &str = "macOS 15.4.0 (arm64)";

    #[test]
    fn prompts_are_localized_and_redacted() {
        let problem = Problem {
            context: "Direct Network",
            error: "bind failed for http://192.168.1.2:7444/?token=secret123&foo=bar",
            status: "token=anotherSecret port=7444",
        };
        let chinese = prompt_for(problem, "zh-Hans", PLATFORM, "1.2.3");
        assert_eq!(
            chinese,
            "排查 Remota (a remote desktop ported from https://github.com/LewisOrton/tailremote) 的以下问题：\n平台: macOS 15.4.0 (arm64)\n版本: 1.2.3\n场景: Direct Network\n\
             错误: bind failed for http://192.168.1.2:7444/?token=<redacted>&foo=bar\n状态: token=<redacted> port=7444"
        );
        let problem = Problem {
            context: "Tailscale host setup",
            error: "exit code 127",
            status: "offline",
        };
        let english = prompt_for(problem, "en", PLATFORM, "1.2.3");
        assert_eq!(
            english,
            "Troubleshoot this issue with Remota (a remote desktop ported from https://github.com/LewisOrton/tailremote):\nPlatform: macOS 15.4.0 (arm64)\nVersion: 1.2.3\n\
             Context: Tailscale host setup\nError: exit code 127\nStatus: offline"
        );
        assert!(build_prompt(problem, "en").contains(brand::VERSION));
    }

    #[test]
    fn only_whole_token_parameters_are_redacted() {
        for (text, expected) in [
            (
                "TOKEN=a,token=b;Token=c)",
                "token=<redacted>,token=<redacted>;token=<redacted>)",
            ),
            ("mytoken=keep my_token=keep", "mytoken=keep my_token=keep"),
            ("token= x token=\"y\"", "token= x token=\"y\""),
            (
                "token=token=x é token=é]",
                "token=<redacted> é token=<redacted>]",
            ),
            ("token=", "token="),
            ("no secrets", "no secrets"),
        ] {
            assert_eq!(redact(text), expected);
        }
    }

    #[test]
    fn prerequisites_are_recognised() {
        assert!(is_simple_tailscale_prerequisite(
            "Connect Tailscale to continue."
        ));
        assert!(is_simple_tailscale_prerequisite(
            "Turn on HTTPS at https://login.tailscale.com/admin/dns first."
        ));
        assert!(!is_simple_tailscale_prerequisite("exit code 127"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_mac_is_described_with_a_full_version() {
        let description = platform_description();
        let version = description
            .strip_prefix("macOS ")
            .and_then(|rest| rest.split(' ').next())
            .unwrap();
        assert!(
            version.split('.').count() >= 3 && version.split('.').all(|n| n.parse::<u32>().is_ok())
        );
        assert_eq!(
            [pad_version("26"), pad_version("15.4")],
            ["26.0.0", "15.4.0"]
        );
    }
}
