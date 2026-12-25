//! Turns names and paths sent by a viewer into safe ones, reading them the way Foundation does.

use std::ffi::{CStr, CString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use objc2::rc::{Retained, autoreleasepool};
use objc2::{ClassType, msg_send};
use objc2_core_foundation::CFString;
use objc2_foundation::{NSURL, NSUUID};
use remota_core::clock;

use super::strings::{ns_string, rust_string};

pub const MAX_RELATIVE_PATH_DEPTH: usize = 32;
pub const MAX_RELATIVE_PATH_BYTES: usize = 1024;
pub const MAX_SEGMENT_BYTES: usize = 255;
pub const MAX_TRANSFER_ID_LENGTH: usize = 48;

/// `None` for a malformed escape, or when the result is not UTF-8.
pub fn percent_decode(text: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let mut digit = || char::from(bytes.next()?).to_digit(16);
        let (high, low) = (digit()?, digit()?);
        decoded.push((high << 4 | low) as u8);
    }
    String::from_utf8(decoded).ok().map(without_mark)
}

/// Foundation drops one byte order mark from the start of text it converts.
fn without_mark(text: String) -> String {
    match text.strip_prefix('\u{FEFF}') {
        Some(rest) => rest.to_owned(),
        None => text,
    }
}

pub fn has_control_bytes(text: &str) -> bool {
    text.bytes().any(|b| b.is_ascii_control())
}

/// Bidirectional controls can make `exe.gpj` read as `jpg.exe`.
pub fn strip_bidi_controls(text: &str) -> String {
    let is_bidi = |c| matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    text.chars().filter(|c| !is_bidi(*c)).collect()
}

/// Foundation's `whitespacesAndNewlines`, which also counts the zero-width space.
pub fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{200B}')
}

pub fn is_valid_transfer_id(id: &str) -> bool {
    (1..=MAX_TRANSFER_ID_LENGTH).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Splits a relative path into names that cannot leave the folder they are joined to.
pub fn parse_safe_relative_path(path: &str) -> Option<Vec<String>> {
    if path.is_empty()
        || path.len() > MAX_RELATIVE_PATH_BYTES
        || path.contains('\\')
        || has_control_bytes(path)
    {
        return None;
    }
    if path.split('/').count() > MAX_RELATIVE_PATH_DEPTH {
        return None;
    }
    path.split('/')
        .map(|segment| {
            // Checked after stripping, so that `.<bidi>.` cannot become `..`.
            let name = strip_bidi_controls(segment);
            let safe = !matches!(name.as_str(), "" | "." | "..")
                && name.len() <= MAX_SEGMENT_BYTES
                && !name.contains(':');
            safe.then_some(name)
        })
        .collect()
}

/// Reduces a possibly percent-encoded name to a single safe path component.
pub fn sanitize_filename(raw: &str) -> String {
    let decoded = percent_decode(raw).unwrap_or_else(|| raw.to_owned());
    let name = strip_bidi_controls(&last_component(&decoded)).replace(['/', ':'], "_");
    match trim(&name) {
        "" | "." | ".." => format!("file-{}", clock::unix_seconds() as i64),
        name => name.to_owned(),
    }
}

/// Resolves `.` and `..` first, like the original's `URL(fileURLWithPath:).lastPathComponent`.
fn last_component(path: &str) -> String {
    // Foundation keeps a NUL escaped rather than ending the name there.
    let path = if path.is_empty() {
        ".".into()
    } else {
        path.replace('\0', "%00")
    };
    let name = autoreleasepool(|_| Some(rust_string(&*file_url(&path)?.lastPathComponent()?)));
    without_mark(name.unwrap_or_default())
}

/// `None` for text that cannot be a path. (The generated binding panics in that case.)
pub fn file_url(path: &str) -> Option<Retained<NSURL>> {
    let path = ns_string(path);
    // SAFETY: `+[NSURL fileURLWithPath:]` takes a string and returns a URL or nil.
    unsafe { msg_send![NSURL::class(), fileURLWithPath: &*path] }
}

/// Whether joining `name` to a folder stays in that folder.
fn is_single_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// `dir/name` in the decomposed Unicode form macOS stores names in. `name` must be safe already.
pub fn child(dir: &Path, name: &str) -> PathBuf {
    debug_assert!(is_single_name(name), "unsafe name {name:?}");
    // Checked again, so that no conversion can undo the earlier checks.
    let stored = file_system_name(name).filter(|stored| is_single_name(stored));
    dir.join(stored.as_deref().unwrap_or(name))
}

fn file_system_name(name: &str) -> Option<String> {
    let name = ns_string(name);
    let name: &CFString = (*name).as_ref();
    let size = name.maximum_size_of_file_system_representation();
    let mut buffer = vec![0u8; usize::try_from(size).ok()?];
    // SAFETY: the buffer has room for `size` bytes, and gets a NUL-terminated string.
    let converted = unsafe { name.file_system_representation(buffer.as_mut_ptr().cast(), size) };
    let stored = CStr::from_bytes_until_nul(&buffer)
        .ok()
        .filter(|_| converted)?;
    stored.to_str().ok().map(str::to_owned)
}

/// The stem and extension by Foundation's `pathExtension` rules.
pub fn split_extension(name: &str) -> (&str, Option<&str>) {
    match name.rsplit_once('.') {
        Some((stem, ext))
            if !matches!(stem, "" | "." | "..") && !ext.is_empty() && !ext.contains(' ') =>
        {
            (stem, Some(ext))
        }
        _ => (name, None),
    }
}

/// Whether the entry itself is a folder; a symlink to a folder is not.
pub fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

pub fn is_writable(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

pub fn has_parent_component(path: &str) -> bool {
    path.split('/').any(|part| part == "..")
}

/// The path with every symlink resolved, in Foundation's spelling (`/tmp`, not `/private/tmp`).
pub fn canonical(path: &str) -> Option<String> {
    autoreleasepool(|_| {
        let path = file_url(path)?
            .URLByResolvingSymlinksInPath()?
            .URLByStandardizingPath()?
            .path()?;
        Some(rust_string(&path))
    })
}

pub fn uuid() -> String {
    rust_string(&NSUUID::UUID().UUIDString())
}

#[cfg(test)]
pub mod testing {
    use std::ops::Deref;

    use super::*;

    /// A fresh folder, removed when dropped.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("remota-transfer-{}", uuid()));
            fs::create_dir(&dir).unwrap();
            // The canonical spelling, so tests can compare paths.
            Self(canonical(dir.to_str().unwrap()).unwrap().into())
        }

        pub fn dir(&self, name: &str) -> PathBuf {
            let dir = self.join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        pub fn file(&self, name: &str, content: &str) -> PathBuf {
            let file = self.join(name);
            fs::write(&file, content).unwrap();
            file
        }
    }

    impl Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::testing::TempDir;
    use super::*;

    #[test]
    fn percent_decoding_matches_foundation() {
        for (raw, expected) in [
            ("a%20b", Some("a b")),
            ("%C3%A9", Some("é")),
            ("%00", Some("\0")),
            ("+", Some("+")),
            ("%", None),
            ("%2", None),
            ("%zz", None),
            ("%+1", None),
            ("%c3", None),
            ("%C0%AF", None),
            ("%ED%A0%80", None),
        ] {
            assert_eq!(percent_decode(raw).as_deref(), expected, "{raw}");
        }
    }

    #[test]
    fn filenames_lose_bidi_controls_and_keep_unicode() {
        assert_eq!(
            sanitize_filename("invoice_\u{202E}gpj.exe"),
            "invoice_gpj.exe"
        );
        let all = "\u{061C}\u{200E}\u{200F}\u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\u{2066}\u{2067}\u{2068}\u{2069}";
        assert_eq!(sanitize_filename(&format!("a{all}b.txt")), "ab.txt");
        assert!(sanitize_filename("\u{202E}").starts_with("file-"));
        assert_eq!(sanitize_filename("测试_ملف.txt"), "测试_ملف.txt");
        // macOS stores names decomposed.
        assert_eq!(
            sanitize_filename("photo_🎉_café.png"),
            "photo_🎉_cafe\u{301}.png"
        );
    }

    /// Expected values were produced by the original Swift function.
    #[test]
    fn filenames_are_reduced_like_the_original() {
        for (raw, expected) in [
            ("a%20b.txt", "a b.txt"),
            ("a%2Fb.txt", "b.txt"),
            ("%2e%2e%2f%2e%2e%2fetc%2fpasswd", "passwd"),
            ("%2F", "_"),
            ("//", "_"),
            ("a/", "a"),
            ("a/.", "a"),
            ("../x", "x"),
            ("%", "%"),
            ("a%ffb", "a%ffb"),
            ("a%00b.txt", "a%00b.txt"),
            ("a:b/c:d", "c_d"),
            (" a b ", "a b"),
            ("\u{200b}x\u{200b}", "x"),
            ("\u{180e}x", "\u{180e}x"),
            ("\n x \n", "x"),
            ("a\nb", "a\nb"),
            ("a\\b", "a\\b"),
            ("...", "..."),
            ("%252e%252e", "%2e%2e"),
            ("a/\u{301}b", "\u{301}b"),
            ("\u{feff}\u{feff}x", "x"),
            ("a/\u{feff}x", "x"),
        ] {
            assert_eq!(sanitize_filename(raw), expected, "{raw:?}");
        }
        for raw in [" ", "\u{202e}..", ".\u{202e}."] {
            assert!(sanitize_filename(raw).starts_with("file-"), "{raw:?}");
        }
        for raw in [
            "",
            ".",
            "..",
            "/",
            "a/..",
            "~",
            "~nobody/x",
            "x\0y",
            "\0",
            &"a/".repeat(50_000),
            &"é".repeat(50_000),
        ] {
            let name = sanitize_filename(raw);
            assert!(is_single_name(&name), "{raw:?} -> {name:?}");
        }
    }

    #[test]
    fn relative_paths_are_split_into_safe_names() {
        let parse = |path: &str| parse_safe_relative_path(path).map(|names| names.join("|"));
        for (path, expected) in [
            ("a/b", "a|b"),
            ("dir/invoice_\u{202E}gpj.exe", "dir|invoice_gpj.exe"),
            ("dir/测试_ملف.txt", "dir|测试_ملف.txt"),
            ("a/ /b.txt ", "a| |b.txt "),
            ("...", "..."),
            ("a/\u{301}b", "a|\u{301}b"),
        ] {
            assert_eq!(parse(path).as_deref(), Some(expected), "{path:?}");
        }
        for path in [
            "",
            "/a",
            "a/",
            "a//b",
            "..",
            "a/../b",
            "a/./b",
            "a:b",
            "a\\b",
            "a\0b",
            "a\nb",
            "\u{7f}",
            "dir/.\u{202E}.",
            "dir/\u{202E}",
            "a/..\u{202e}/b",
        ] {
            assert_eq!(parse(path), None, "{path:?}");
        }
    }

    /// Swift splits on characters, and `/` plus a combining mark is one character, so the original
    /// takes these as a single name and climbs out of the folder.
    #[test]
    fn combining_marks_cannot_hide_a_parent_component() {
        for path in [
            "../\u{301}b",
            "a/../\u{301}b",
            "a/../\u{200d}b",
            "/\u{301}b",
        ] {
            assert_eq!(parse_safe_relative_path(path), None, "{path:?}");
        }
    }

    #[test]
    fn relative_path_limits() {
        let deep = |n| vec!["a"; n].join("/");
        assert_eq!(parse_safe_relative_path(&deep(32)).unwrap().len(), 32);
        assert_eq!(parse_safe_relative_path(&deep(33)), None);
        assert!(parse_safe_relative_path(&"a".repeat(255)).is_some());
        assert_eq!(parse_safe_relative_path(&"a".repeat(256)), None);
        let long = |n: usize| format!("{}{}", "ab/".repeat(3), "c".repeat(n));
        assert!(parse_safe_relative_path(&long(255)).is_some());
        assert_eq!(
            parse_safe_relative_path(&[&*"a".repeat(255); 5].join("/")),
            None
        );
    }

    #[test]
    fn transfer_ids() {
        for id in ["a", "A-z_09", &"x".repeat(48)] {
            assert!(is_valid_transfer_id(id), "{id}");
        }
        for id in ["", "a b", "a/b", "..", "é", &"x".repeat(49)] {
            assert!(!is_valid_transfer_id(id), "{id}");
        }
    }

    /// Expected values were produced by Foundation.
    #[test]
    fn extensions_follow_foundation() {
        for (name, stem, ext) in [
            ("a.txt", "a", "txt"),
            ("a.tar.gz", "a.tar", "gz"),
            ("..foo.txt", "..foo", "txt"),
            ("....txt", "...", "txt"),
            (". .a", ". ", "a"),
            (".a.b", ".a", "b"),
        ] {
            assert_eq!(split_extension(name), (stem, Some(ext)), "{name}");
        }
        for name in [
            "a", ".bashrc", "foo.", "foo..", "a.b c", "a. txt", "...", "..a", "...a", "a.b.",
        ] {
            assert_eq!(split_extension(name), (name, None), "{name}");
        }
    }

    #[test]
    fn children_are_stored_decomposed() {
        let dir = Path::new("/tmp/x");
        assert_eq!(child(dir, "caf\u{e9}.png"), dir.join("cafe\u{301}.png"));
        assert_eq!(child(dir, "\u{212b} 测试 😀"), dir.join("\u{212b} 测试 😀"));
        for name in [
            &*"a".repeat(100_000),
            "\u{feff}",
            "\u{feff}..",
            "\u{feff}.",
            "~",
            "\u{ffff}",
            "a%2Fb",
        ] {
            assert_eq!(child(dir, name), dir.join(name));
        }
    }

    #[test]
    fn folders_and_links() {
        let tmp = TempDir::new();
        let real = tmp.dir("real");
        let link = tmp.join("link");
        symlink(&real, &link).unwrap();
        assert!(is_real_dir(&real) && !is_real_dir(&link) && !is_real_dir(&tmp.file("f", "")));
        assert!(!is_real_dir(&tmp.join("missing")));
        assert_eq!(canonical(link.to_str().unwrap()).as_deref(), real.to_str());
        assert_eq!(canonical("/private/tmp").as_deref(), Some("/tmp"));
        assert!(is_writable(&real) && !is_writable(Path::new("/System")));
        assert!(has_parent_component("/a/../b") && !has_parent_component("/a/..b/c.."));
    }
}
