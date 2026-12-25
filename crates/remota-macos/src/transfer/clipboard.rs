//! Reads and writes the host clipboard. Every pasteboard call runs on the main thread.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, ClassType, class, msg_send};
use objc2_app_kit::{
    NSImage, NSPasteboard, NSPasteboardType, NSPasteboardTypeHTML, NSPasteboardTypePDF,
    NSPasteboardTypePNG, NSPasteboardTypeRTFD, NSPasteboardTypeString, NSPasteboardTypeTIFF,
    NSPasteboardURLReadingFileURLsOnlyKey, NSPasteboardWriting,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSNotFound, NSNumber, NSStringCompareOptions, NSURL,
};
use parking_lot::Mutex;
use remota_core::control_frame::{self, ClipboardFileRecord};
use remota_core::traits::ClipboardFile;
use remota_core::{PlatformError, Result};

use super::paths;
use super::strings::{ns_string, rust_string};
use super::uploads::prune_clipboard_files;
use crate::main_thread::run_sync;

pub const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
/// Longer text is announced, and fetched by the viewer over HTTP.
const MAX_PUSHED_TEXT_BYTES: usize = 64 * 1024;
const MAX_EXPORTED_FILES: usize = 16;
const MAX_SCANNED_URLS: usize = 64;
const MAX_DOWNLOADS: usize = 64;

/// Password managers mark secrets with these.
const SECRET_TYPES: [&str; 2] = [
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
];
const INLINE_IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];
const MEDIA_PATTERN: &str = r"<(?:img|svg|picture|canvas|video|object)\b|data:image/";

#[derive(Debug, Clone)]
pub enum Board {
    General,
    /// A private pasteboard that no other app looks at.
    Named(String),
}

impl Board {
    fn open(&self) -> Retained<NSPasteboard> {
        match self {
            Self::General => NSPasteboard::generalPasteboard(),
            Self::Named(name) => NSPasteboard::pasteboardWithName(&ns_string(name)),
        }
    }
}

#[derive(Default)]
struct State {
    /// The change count already reported to viewers, or caused by us.
    seen: Option<isize>,
    downloads: HashMap<String, (PathBuf, String)>,
    /// Tokens, oldest first.
    order: VecDeque<String>,
}

pub struct Clipboard {
    board: Board,
    /// Where uploads meant for the clipboard are stored.
    files_dir: PathBuf,
    state: Mutex<State>,
}

struct ExportedFile {
    path: PathBuf,
    name: String,
    size: u64,
}

impl Clipboard {
    pub fn new(board: Board, files_dir: PathBuf) -> Self {
        Self {
            board,
            files_dir,
            state: Mutex::default(),
        }
    }

    fn with_board<R: Send>(&self, f: impl FnOnce(&NSPasteboard) -> R + Send) -> R {
        run_sync(|_| autoreleasepool(|_| f(&self.board.open())))
    }

    /// Empty when there is no text, or when it is secret or too long.
    pub fn text(&self) -> String {
        self.with_board(|board| {
            let text = if is_secret(board) {
                None
            } else {
                string(board, text_type())
            };
            text.filter(|text| text.len() <= MAX_TEXT_BYTES)
                .unwrap_or_default()
        })
    }

    pub fn set_content(&self, text: Option<&str>, html: Option<&str>) -> Result<()> {
        if text.map_or(0, str::len) + html.map_or(0, str::len) > MAX_TEXT_BYTES {
            return Err(PlatformError::new(
                "Clipboard content exceeds 2 MB limit.",
                413,
            ));
        }
        let html = html.filter(|html| !html.is_empty());
        // An empty text still clears the clipboard, unless there is HTML to go with it.
        let text = text.filter(|text| !text.is_empty() || html.is_none());
        self.replace(|board| {
            if let Some(html) = html {
                board.setString_forType(&ns_string(html), html_type());
            }
            if let Some(text) = text {
                board.setString_forType(&ns_string(text), text_type());
            }
        });
        Ok(())
    }

    /// Finds earlier clipboard uploads by their stored path, skipping any that are not plain files
    /// or folders all the way down.
    pub fn resolve_files(&self, names: &[String]) -> Result<Vec<ClipboardFile>> {
        let files: Vec<_> = if paths::is_real_dir(&self.files_dir) {
            names
                .iter()
                .filter_map(|name| resolve_file(&self.files_dir, name))
                .collect()
        } else {
            Vec::new()
        };
        if files.is_empty() {
            return Err(PlatformError::new("No valid clipboard files.", 400));
        }
        Ok(files)
    }

    pub fn prune_files(&self) {
        prune_clipboard_files(&self.files_dir);
    }

    pub fn write_files(&self, files: &[ClipboardFile]) {
        if files.is_empty() {
            return;
        }
        self.replace(|board| {
            let mut objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = Vec::new();
            let urls: Vec<_> = files
                .iter()
                .filter_map(|file| file_url(&file.path))
                .collect();
            // Chat and design apps paste a single picture inline when the image itself is there too.
            if let ([file], [url]) = (files, &*urls)
                && is_inline_image(file)
                && let Some(image) = NSImage::initWithContentsOfURL(NSImage::alloc(), url)
            {
                objects.push(ProtocolObject::from_retained(image));
            }
            objects.extend(urls.into_iter().map(ProtocolObject::from_retained));
            board.writeObjects(&NSArray::from_retained_slice(&objects));
        });
    }

    fn replace(&self, write: impl FnOnce(&NSPasteboard) + Send) {
        self.with_board(|board| {
            board.clearContents();
            write(board);
            self.state.lock().seen = Some(board.changeCount());
        });
    }

    pub fn download(&self, token: &str) -> Option<(PathBuf, String)> {
        self.state.lock().downloads.get(token).cloned()
    }

    /// Treats what is on the clipboard now as already reported.
    pub fn mark_seen(&self) {
        self.with_board(|board| self.state.lock().seen = Some(board.changeCount()));
    }

    /// The message for viewers when the clipboard has changed since the last call.
    pub fn poll(&self) -> Option<Vec<u8>> {
        self.with_board(|board| {
            let count = board.changeCount();
            if self.state.lock().seen.replace(count) == Some(count) || is_secret(board) {
                return None;
            }
            let files = copied_files(board);
            if files.is_empty() {
                describe_content(board)
            } else {
                self.offer_downloads(files)
            }
        })
    }

    fn offer_downloads(&self, files: Vec<ExportedFile>) -> Option<Vec<u8>> {
        let mut state = self.state.lock();
        let records: Vec<_> = files
            .into_iter()
            .map(|file| {
                let token = paths::uuid();
                state.offer(token.clone(), file.path, file.name.clone());
                ClipboardFileRecord {
                    size: file.size,
                    token,
                    name: file.name,
                }
            })
            .collect();
        control_frame::encode_clipboard_files(&records)
    }
}

impl State {
    fn offer(&mut self, token: String, path: PathBuf, name: String) {
        while self.order.len() >= MAX_DOWNLOADS {
            if let Some(oldest) = self.order.pop_front() {
                self.downloads.remove(&oldest);
            }
        }
        self.downloads.insert(token.clone(), (path, name));
        self.order.push_back(token);
    }
}

fn text_type() -> &'static NSPasteboardType {
    // SAFETY: a constant string AppKit defines.
    unsafe { NSPasteboardTypeString }
}

fn html_type() -> &'static NSPasteboardType {
    // SAFETY: a constant string AppKit defines.
    unsafe { NSPasteboardTypeHTML }
}

fn string(board: &NSPasteboard, kind: &NSPasteboardType) -> Option<String> {
    board.stringForType(kind).map(|text| rust_string(&text))
}

fn is_secret(board: &NSPasteboard) -> bool {
    board.types().is_some_and(|types| {
        types
            .iter()
            .any(|kind| SECRET_TYPES.contains(&rust_string(&kind).as_str()))
    })
}

fn file_url(path: &Path) -> Option<Retained<NSURL>> {
    paths::file_url(&path.to_string_lossy())
}

fn is_inline_image(file: &ClipboardFile) -> bool {
    let name = file.path.file_name().unwrap_or_default().to_string_lossy();
    let (_, ext) = paths::split_extension(&name);
    file.is_regular_file
        && ext.is_some_and(|ext| INLINE_IMAGE_EXTENSIONS.contains(&ext.to_lowercase().as_str()))
}

fn resolve_file(dir: &Path, name: &str) -> Option<ClipboardFile> {
    let names = paths::parse_safe_relative_path(name)?;
    let (leaf, folders) = names.split_last()?;
    let mut path = dir.to_owned();
    for folder in folders {
        path = paths::child(&path, folder);
        if !paths::is_real_dir(&path) {
            return None;
        }
    }
    path = paths::child(&path, leaf);
    let meta = fs::symlink_metadata(&path).ok()?;
    (meta.is_file() || meta.is_dir()).then(|| ClipboardFile {
        path,
        is_regular_file: meta.is_file(),
    })
}

/// Non-empty files among the copied file URLs.
fn copied_files(board: &NSPasteboard) -> Vec<ExportedFile> {
    let classes = NSArray::from_slice(&[NSURL::class()]);
    let yes = NSNumber::new_bool(true);
    // SAFETY: a constant string AppKit defines.
    let files_only = unsafe { NSPasteboardURLReadingFileURLsOnlyKey };
    let options = NSDictionary::from_slices(&[files_only], &[yes.as_ref() as &AnyObject]);
    // SAFETY: `NSURL` can be read from a pasteboard, and the option takes a boolean number.
    let objects = unsafe { board.readObjectsForClasses_options(&classes, Some(&options)) };
    let Some(objects) = objects else {
        return Vec::new();
    };
    let urls = objects
        .iter()
        .take(MAX_SCANNED_URLS)
        .filter_map(|object| object.downcast::<NSURL>().ok());
    urls.filter_map(|url| exported_file(&url))
        .take(MAX_EXPORTED_FILES)
        .collect()
}

fn exported_file(url: &NSURL) -> Option<ExportedFile> {
    // Finder may give a file reference URL, which has an id in place of the name.
    let url = url.filePathURL()?;
    let path = PathBuf::from(rust_string(&*url.path()?));
    if fs::metadata(&path).ok()?.is_dir() {
        return None;
    }
    let size = fs::symlink_metadata(&path).ok()?.len();
    let name = rust_string(&*url.lastPathComponent()?);
    (size > 0).then_some(ExportedFile { path, name, size })
}

fn describe_content(board: &NSPasteboard) -> Option<Vec<u8>> {
    let types = board
        .types()
        .map(|types| types.to_vec())
        .unwrap_or_default();
    let text = string(board, text_type()).filter(|text| !text.is_empty());
    let has_media = || {
        types.iter().any(|kind| is_image_or_attachment(kind))
            || string(board, html_type()).is_some_and(|html| html_contains_media(&html))
    };
    if has_media() || (!types.is_empty() && text.is_none()) {
        return Some(control_frame::encode_clipboard_rich());
    }
    let text = text.filter(|text| text.len() <= MAX_TEXT_BYTES)?;
    Some(if text.len() <= MAX_PUSHED_TEXT_BYTES {
        control_frame::encode_clipboard_text(&text)
    } else {
        control_frame::encode_clipboard_text_fetch()
    })
}

#[link(name = "UniformTypeIdentifiers", kind = "framework")]
unsafe extern "C" {
    static UTTypeImage: &'static AnyObject;
}

fn is_image_or_attachment(kind: &NSPasteboardType) -> bool {
    // SAFETY: constant strings AppKit defines.
    let attachments = unsafe {
        [
            NSPasteboardTypePNG,
            NSPasteboardTypeTIFF,
            NSPasteboardTypePDF,
            NSPasteboardTypeRTFD,
        ]
    };
    if attachments.contains(&kind) {
        return true;
    }
    // SAFETY: `+[UTType typeWithIdentifier:]` takes a string and returns a `UTType` or nil, and
    // `-conformsToType:` takes another `UTType`, which `UTTypeImage` is.
    unsafe {
        let kind: Option<Retained<AnyObject>> = msg_send![class!(UTType), typeWithIdentifier: kind];
        kind.is_some_and(|kind| msg_send![&*kind, conformsToType: UTTypeImage])
    }
}

/// Whether the HTML would lose pictures if only its text were sent.
fn html_contains_media(html: &str) -> bool {
    let options = NSStringCompareOptions::RegularExpressionSearch
        | NSStringCompareOptions::CaseInsensitiveSearch;
    let found = ns_string(html).rangeOfString_options(&ns_string(MEDIA_PATTERN), options);
    found.location != NSNotFound as usize
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// A pasteboard of the test's own, released when dropped.
    pub struct PrivateBoard(pub String);

    impl PrivateBoard {
        pub fn new() -> Self {
            Self(format!("app.remota.test.{}", paths::uuid()))
        }

        pub fn board(&self) -> Board {
            Board::Named(self.0.clone())
        }

        pub fn with<R: Send>(&self, f: impl FnOnce(&NSPasteboard) -> R + Send) -> R {
            run_sync(|_| autoreleasepool(|_| f(&self.board().open())))
        }

        /// What another app does when the user copies something.
        pub fn copy(&self, items: &[(&str, &[u8])]) {
            self.with(|board| {
                board.clearContents();
                for (kind, data) in items {
                    let data = objc2_foundation::NSData::with_bytes(data);
                    assert!(board.setData_forType(Some(&data), &ns_string(kind)));
                }
            });
        }
    }

    /// Whether what is on the clipboard has been compared with anything yet.
    pub fn has_seen_any(clipboard: &Clipboard) -> bool {
        clipboard.state.lock().seen.is_some()
    }

    impl Drop for PrivateBoard {
        fn drop(&mut self) {
            self.with(|board| {
                board.clearContents();
                // SAFETY: nothing uses this private pasteboard any more.
                let _: () = unsafe { msg_send![board, releaseGlobally] };
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use remota_core::control_frame::{ControlFrame, decode};

    use super::super::paths::testing::TempDir;
    use super::testing::PrivateBoard;
    use super::*;

    const TEXT: &str = "public.utf8-plain-text";
    const HTML: &str = "public.html";
    const PNG_HEADER: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    const RICH_HTML: &str = r#"hello<b>rich</b><img src="data:image/png;base64,iVBORw0KGgo=">"#;

    fn clipboard(board: &PrivateBoard) -> Clipboard {
        Clipboard::new(board.board(), "/nonexistent".into())
    }

    fn poll(clipboard: &Clipboard) -> Option<ControlFrame> {
        clipboard
            .poll()
            .map(|frame| decode(&frame).expect("a valid frame"))
    }

    fn text_frame(text: &str) -> Option<ControlFrame> {
        Some(ControlFrame::ClipboardText {
            fetch: false,
            text: text.into(),
        })
    }

    #[test]
    fn images_and_attachments_are_announced_as_rich() {
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        board.copy(&[("public.png", PNG_HEADER)]);
        assert_eq!(clipboard.poll(), Some(vec![0x15]));
        assert_eq!(clipboard.poll(), None);
        for kind in [
            "public.tiff",
            "com.adobe.pdf",
            "com.apple.flat-rtfd",
            "public.jpeg",
            "org.webmproject.webp",
        ] {
            board.copy(&[(kind, b"x"), (TEXT, b"text")]);
            assert_eq!(
                poll(&clipboard),
                Some(ControlFrame::ClipboardRich),
                "{kind}"
            );
        }
        // Something with no text at all.
        board.copy(&[("app.remota.unknown", b"x")]);
        assert_eq!(poll(&clipboard), Some(ControlFrame::ClipboardRich));
    }

    #[test]
    fn html_is_rich_only_with_media() {
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        board.copy(&[(HTML, RICH_HTML.as_bytes()), (TEXT, b"hellorich")]);
        assert_eq!(poll(&clipboard), Some(ControlFrame::ClipboardRich));
        board.copy(&[(HTML, b"<b>hello</b>"), (TEXT, b"hello")]);
        assert_eq!(poll(&clipboard), text_frame("hello"));
    }

    #[test]
    fn media_is_found_in_html() {
        for html in [
            "<img>",
            "<IMG src=x>",
            "a <svg/>",
            "<Video\n>",
            "url(DATA:IMAGE/png)",
            "<object>",
        ] {
            assert!(html_contains_media(html), "{html}");
        }
        for html in [
            "",
            "<b>img</b>",
            "<image>",
            "<imgs>",
            "< img>",
            "data:text/plain",
            "<svg_x>",
        ] {
            assert!(!html_contains_media(html), "{html}");
        }
    }

    #[test]
    fn our_own_writes_are_not_echoed() {
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        clipboard
            .set_content(Some("hellorich"), Some(RICH_HTML))
            .unwrap();
        let read = |kind: &str| board.with(|board| string(board, &ns_string(kind)));
        assert_eq!(read(HTML).as_deref(), Some(RICH_HTML));
        assert_eq!(read(TEXT).as_deref(), Some("hellorich"));
        assert_eq!(poll(&clipboard), None);

        clipboard.set_content(Some(""), Some("<b>x</b>")).unwrap();
        assert_eq!(
            (read(HTML).as_deref(), read(TEXT)),
            (Some("<b>x</b>"), None)
        );
        clipboard.set_content(Some(""), None).unwrap();
        assert_eq!((read(HTML), clipboard.text()), (None, String::new()));
    }

    #[test]
    fn text_arrives_unchanged() {
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        for text in ["a\r\nb", "a\0b", "e\u{301} é 测试 😀"] {
            clipboard.set_content(Some(text), None).unwrap();
            assert_eq!(clipboard.text(), text);
        }
    }

    #[test]
    fn content_is_limited_to_two_megabytes() {
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        let half = "x".repeat(MAX_TEXT_BYTES / 2);
        clipboard.set_content(Some(&half), Some(&half)).unwrap();
        let error = clipboard
            .set_content(Some(&half), Some(&format!("{half}x")))
            .unwrap_err();
        assert_eq!(
            (error.status, error.message.as_str()),
            (413, "Clipboard content exceeds 2 MB limit.")
        );
        assert_eq!(clipboard.text().len(), half.len());

        board.copy(&[(TEXT, "x".repeat(MAX_TEXT_BYTES + 1).as_bytes())]);
        assert_eq!((clipboard.text(), clipboard.poll()), (String::new(), None));
    }

    #[test]
    fn copied_files_get_download_tokens() {
        let tmp = TempDir::new();
        let dir = tmp.dir("subdir");
        let paths = [
            dir,
            tmp.file("empty.txt", ""),
            tmp.file("one.txt", "alpha"),
            tmp.file("two.bin", "beta123"),
        ];
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        copy_files(&board, &paths);

        let Some(ControlFrame::ClipboardFiles(files)) = poll(&clipboard) else {
            panic!("expected files")
        };
        let summary: Vec<_> = files
            .iter()
            .map(|file| (file.name.as_str(), file.size))
            .collect();
        assert_eq!(summary, [("one.txt", 5), ("two.bin", 7)]);
        assert_eq!(
            clipboard.download(&files[0].token),
            Some((paths[2].clone(), "one.txt".into()))
        );
        assert_eq!(
            clipboard.download(&files[1].token),
            Some((paths[3].clone(), "two.bin".into()))
        );
        assert_eq!(clipboard.download("nope"), None);
    }

    fn copy_files(board: &PrivateBoard, paths: &[PathBuf]) {
        board.with(|board| {
            board.clearContents();
            let urls: Vec<_> = paths
                .iter()
                .map(|path| ProtocolObject::from_retained(file_url(path).unwrap()))
                .collect();
            assert!(board.writeObjects(&NSArray::from_retained_slice(&urls)));
        });
    }

    #[test]
    fn at_most_sixteen_files_are_offered_and_sixty_four_remembered() {
        let tmp = TempDir::new();
        let paths: Vec<_> = (0..20).map(|i| tmp.file(&format!("{i:02}"), "x")).collect();
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        let mut batches = Vec::new();
        for _ in 0..5 {
            copy_files(&board, &paths);
            let Some(ControlFrame::ClipboardFiles(files)) = poll(&clipboard) else {
                panic!("expected files")
            };
            assert_eq!((files.len(), files[15].name.as_str()), (16, "15"));
            batches.push(files);
        }
        let known = |batch: usize| {
            batches[batch]
                .iter()
                .filter(|f| clipboard.download(&f.token).is_some())
                .count()
        };
        assert_eq!([known(0), known(1), known(4)], [0, 16, 16]);
    }

    #[test]
    fn secrets_are_never_sent() {
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        for marker in SECRET_TYPES {
            board.copy(&[(TEXT, b"super-secret-password"), (marker, b"")]);
            assert_eq!(
                (clipboard.poll(), clipboard.text()),
                (None, String::new()),
                "{marker}"
            );
        }
        board.copy(&[(TEXT, b"plain-after-secret")]);
        assert_eq!(poll(&clipboard), text_frame("plain-after-secret"));
        assert_eq!(clipboard.text(), "plain-after-secret");
        // Too long to push, so the viewer is told to fetch it.
        board.copy(&[(TEXT, "x".repeat(70 * 1024).as_bytes())]);
        assert_eq!(
            poll(&clipboard),
            Some(ControlFrame::ClipboardText {
                fetch: true,
                text: String::new()
            })
        );
    }

    #[test]
    fn what_was_there_before_watching_is_not_reported() {
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        board.copy(&[(TEXT, b"old")]);
        clipboard.mark_seen();
        assert_eq!(clipboard.poll(), None);
        board.copy(&[(TEXT, b"new")]);
        assert_eq!(poll(&clipboard), text_frame("new"));
    }

    #[test]
    fn stored_files_are_resolved_without_following_links() {
        let tmp = TempDir::new();
        let dir = tmp.dir("Clipboard");
        tmp.dir("Clipboard/t1/folder");
        let file = tmp.file("Clipboard/t1/a.txt", "x");
        tmp.file("outside.txt", "secret");
        symlink(tmp.join("outside.txt"), dir.join("link")).unwrap();
        symlink(&*tmp, dir.join("up")).unwrap();
        let board = PrivateBoard::new();
        let clipboard = Clipboard::new(board.board(), dir.clone());
        let resolve = |names: &[&str]| {
            clipboard.resolve_files(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
        };

        let names = [
            "t1/a.txt",
            "../outside.txt",
            "link",
            "up/outside.txt",
            "t1/a.txt/x",
            "missing",
            "",
            "t1/folder",
        ];
        let expected = [
            ClipboardFile {
                path: file,
                is_regular_file: true,
            },
            ClipboardFile {
                path: dir.join("t1/folder"),
                is_regular_file: false,
            },
        ];
        assert_eq!(resolve(&names).unwrap(), expected);
        // Stored paths are literal, not percent-encoded.
        for bad in [&["t1%2Fa.txt"][..], &["link", "/etc/passwd"], &[]] {
            let error = resolve(bad).unwrap_err();
            assert_eq!(
                (error.status, error.message.as_str()),
                (400, "No valid clipboard files.")
            );
        }
        let gone = Clipboard::new(board.board(), tmp.join("gone"));
        assert_eq!(
            gone.resolve_files(&["t1/a.txt".into()]).unwrap_err().status,
            400
        );
    }

    /// A PNG of one red pixel.
    const PIXEL: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, 0x49, 0x48, 0x44, 0x52, 0,
        0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1F, 0x15, 0xC4, 0x89, 0, 0, 0, 0x0D, 0x49, 0x44,
        0x41, 0x54, 0x78, 0xDA, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0, 5, 0, 1, 0xFF, 0x56, 0xC7,
        0x2F, 0x0D, 0, 0, 0, 0, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn files_are_written_as_urls_and_a_single_picture_also_inline() {
        let tmp = TempDir::new();
        let picture = tmp.join("shot.PNG");
        fs::write(&picture, PIXEL).unwrap();
        let regular = |path: PathBuf| ClipboardFile {
            path,
            is_regular_file: true,
        };
        let (picture, note) = (regular(picture), regular(tmp.file("note.txt", "x")));
        let board = PrivateBoard::new();
        let clipboard = clipboard(&board);
        let written = || {
            board.with(|board| {
                let has_image = board
                    .types()
                    .unwrap()
                    .iter()
                    .any(|kind| is_image_or_attachment(&kind));
                (
                    copied_files(board)
                        .into_iter()
                        .map(|file| file.path)
                        .collect::<Vec<_>>(),
                    has_image,
                )
            })
        };

        clipboard.write_files(std::slice::from_ref(&picture));
        assert_eq!(written(), (vec![picture.path.clone()], true));
        assert_eq!(clipboard.poll(), None);
        clipboard.write_files(&[picture.clone(), note.clone()]);
        assert_eq!(
            written(),
            (vec![picture.path.clone(), note.path.clone()], false)
        );
        clipboard.write_files(std::slice::from_ref(&note));
        assert_eq!(written(), (vec![note.path.clone()], false));
        // Nothing to write leaves the clipboard alone.
        clipboard.write_files(&[]);
        assert_eq!(written().0, [note.path]);
    }
}
