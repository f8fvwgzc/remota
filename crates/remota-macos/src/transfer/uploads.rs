//! Creates the file or folder an upload is written to, never replacing anything.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::darwin::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use objc2::rc::autoreleasepool;
use objc2_foundation::{
    NSError, NSFileManager, NSPOSIXErrorDomain, NSSearchPathDirectory, NSSearchPathDomainMask,
    NSTemporaryDirectory,
};
use remota_core::traits::{UploadRequest, UploadTarget};
use remota_core::{PlatformError, Result, brand};

use super::folders::{FolderLease, Folders};
use super::paths;
use super::strings::rust_string;

const CLIPBOARD_FILE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const UF_HIDDEN: u32 = 0x8000;

/// The folders uploads go to by name.
#[derive(Debug, Clone)]
pub struct Places {
    pub desktop: PathBuf,
    pub downloads: PathBuf,
    pub clipboard: PathBuf,
}

impl Default for Places {
    fn default() -> Self {
        Self {
            desktop: user_folder(NSSearchPathDirectory::DesktopDirectory, "Desktop"),
            downloads: user_folder(NSSearchPathDirectory::DownloadsDirectory, "Downloads"),
            clipboard: temporary_folder().join(format!("{}Clipboard", brand::APP_NAME)),
        }
    }
}

fn user_folder(directory: NSSearchPathDirectory, name: &str) -> PathBuf {
    let system = autoreleasepool(|_| {
        let urls = NSFileManager::defaultManager()
            .URLsForDirectory_inDomains(directory, NSSearchPathDomainMask::UserDomainMask);
        Some(PathBuf::from(rust_string(&*urls.firstObject()?.path()?)))
    });
    system.unwrap_or_else(|| {
        std::env::home_dir()
            .unwrap_or_else(|| "/".into())
            .join(name)
    })
}

/// The user's private one, whatever `$TMPDIR` says. (`std::env::temp_dir` would follow it.)
fn temporary_folder() -> PathBuf {
    autoreleasepool(|_| rust_string(&NSTemporaryDirectory()).into())
}

/// Shows the text macOS has for an I/O error.
fn posix_error(error: &io::Error) -> PlatformError {
    let Some(code) = error.raw_os_error() else {
        return PlatformError::internal(error.to_string());
    };
    // SAFETY: `NSPOSIXErrorDomain` is a constant string Foundation defines.
    let error = NSError::new(code as isize, unsafe { NSPOSIXErrorDomain });
    PlatformError::internal(rust_string(&error.localizedDescription()))
}

pub struct Uploads {
    places: Places,
    folders: Arc<Folders>,
}

impl Uploads {
    pub fn new(places: Places, folders: Arc<Folders>) -> Self {
        Self { places, folders }
    }

    pub fn create(&self, request: &UploadRequest) -> Result<UploadTarget> {
        let transfer_id = request.transfer_id.as_deref().filter(|id| !id.is_empty());
        if transfer_id.is_some_and(|id| !paths::is_valid_transfer_id(id)) {
            return Err(PlatformError::new("Invalid transfer ID.", 400));
        }
        let (mut dirs, leaf) = entry_names(request)?;
        let (base, lease) = self.base_dir(request)?;
        if let Some(id) = transfer_id {
            if request.destination == "clipboard" {
                dirs.insert(0, id.to_owned());
            } else if let Some(top) = dirs.first_mut() {
                *top = self
                    .folders
                    .reserve_top_dir(&base, &request.destination, id, top)?;
            }
        }
        let dir = ensure_subdirectories(base, &dirs)?;
        let Some(leaf) = leaf else {
            return Ok(UploadTarget {
                path: dir,
                file: None,
                relative_path: dirs.join("/"),
                lease: None,
            });
        };
        let (path, file) =
            create_exclusive_file(&dir, &leaf).map_err(|error| posix_error(&error))?;
        dirs.extend(
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned()),
        );
        let lease = lease.map(|lease| Box::new(lease) as _);
        Ok(UploadTarget {
            path,
            file: Some(file),
            relative_path: dirs.join("/"),
            lease,
        })
    }

    fn base_dir(&self, request: &UploadRequest) -> Result<(PathBuf, Option<FolderLease>)> {
        match request.destination.as_str() {
            "folder" => {
                let folder = request
                    .destination_path
                    .as_deref()
                    .filter(|path| !path.is_empty());
                let folder =
                    folder.ok_or_else(|| PlatformError::new("Missing destination folder.", 400))?;
                let (path, lease) = self.folders.lease(folder)?;
                Ok((path.into(), Some(lease)))
            }
            "desktop" => Ok((self.places.desktop.clone(), None)),
            "clipboard" => {
                let dir = &self.places.clipboard;
                fs::create_dir_all(dir).map_err(|error| posix_error(&error))?;
                if !paths::is_real_dir(dir) {
                    return Err(PlatformError::internal("Invalid clipboard directory."));
                }
                prune_clipboard_files(dir);
                Ok((dir.clone(), None))
            }
            _ => Ok((self.places.downloads.clone(), None)),
        }
    }
}

/// The folders to create, and the file name unless the entry is itself a folder.
fn entry_names(request: &UploadRequest) -> Result<(Vec<String>, Option<String>)> {
    let mut names = match request
        .relative_path
        .as_deref()
        .filter(|path| !path.is_empty())
    {
        Some(path) => paths::percent_decode(path)
            .and_then(|path| paths::parse_safe_relative_path(&path))
            .ok_or_else(|| PlatformError::new("Invalid relative path.", 400))?,
        None => vec![paths::sanitize_filename(&request.filename)],
    };
    let leaf = if request.is_directory {
        None
    } else {
        names.pop()
    };
    Ok((names, leaf))
}

fn ensure_subdirectories(root: PathBuf, names: &[String]) -> Result<PathBuf> {
    names.iter().try_fold(root, |dir, name| {
        let dir = paths::child(&dir, name);
        if fs::symlink_metadata(&dir).is_ok() {
            return if paths::is_real_dir(&dir) {
                Ok(dir)
            } else {
                Err(PlatformError::new("Invalid destination directory.", 400))
            };
        }
        // Another file of the same upload may have created it in the meantime.
        if DirBuilder::new().create(&dir).is_err() && !paths::is_real_dir(&dir) {
            return Err(PlatformError::internal(
                "Could not create destination subdirectory.",
            ));
        }
        Ok(dir)
    })
}

/// Creates `name`, or `name (1)` and so on when taken.
fn create_exclusive_file(dir: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    let (stem, ext) = paths::split_extension(name);
    let numbered = (1..=999).map(|i| match ext {
        Some(ext) => format!("{stem} ({i}).{ext}"),
        None => format!("{stem} ({i})"),
    });
    let last_resort = std::iter::once_with(|| format!("{}-{name}", paths::uuid()));
    for candidate in std::iter::once(name.to_owned())
        .chain(numbered)
        .chain(last_resort)
    {
        let path = paths::child(dir, &candidate);
        // `create_new` neither follows a symlink nor opens an existing file.
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::from_raw_os_error(libc::EEXIST))
}

/// Deletes clipboard uploads that are more than a day old.
pub fn prune_clipboard_files(dir: &Path) {
    if !paths::is_real_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let Some(cutoff) = SystemTime::now().checked_sub(CLIPBOARD_FILE_TTL) else {
        return;
    };
    for entry in entries.flatten() {
        // Describes a symlink itself, not its target.
        let Ok(meta) = entry.metadata() else { continue };
        let hidden = entry.file_name().as_encoded_bytes().starts_with(b".")
            || meta.st_flags() & UF_HIDDEN != 0;
        if hidden || meta.modified().is_ok_and(|modified| modified >= cutoff) {
            continue;
        }
        let path = entry.path();
        // Best effort: whatever cannot be deleted now is tried again next time.
        let _ = if meta.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::super::paths::testing::TempDir;
    use super::*;

    struct Fixture {
        tmp: TempDir,
        folders: Arc<Folders>,
        uploads: Uploads,
    }

    fn fixture() -> Fixture {
        let tmp = TempDir::new();
        let places = Places {
            desktop: tmp.dir("Desktop"),
            downloads: tmp.dir("Downloads"),
            clipboard: tmp.join("Clipboard"),
        };
        let folders = Arc::new(Folders::default());
        Fixture {
            tmp,
            folders: folders.clone(),
            uploads: Uploads::new(places, folders),
        }
    }

    fn request(destination: &str, filename: &str) -> UploadRequest {
        UploadRequest {
            filename: filename.into(),
            destination: destination.into(),
            ..Default::default()
        }
    }

    fn in_folder(destination: &str, relative_path: &str, transfer_id: &str) -> UploadRequest {
        UploadRequest {
            relative_path: Some(relative_path.into()),
            transfer_id: Some(transfer_id.into()),
            ..request(destination, "ignored")
        }
    }

    impl Fixture {
        /// Where the upload went, relative to the fixture's folder.
        fn create(&self, request: &UploadRequest) -> (String, String) {
            let target = self.uploads.create(request).unwrap();
            assert_eq!(target.file.is_none(), request.is_directory);
            let path = target
                .path
                .strip_prefix(&*self.tmp)
                .expect("stays inside")
                .to_str()
                .unwrap()
                .to_owned();
            (path, target.relative_path)
        }

        fn error(&self, request: &UploadRequest) -> (u16, String) {
            let error = self.uploads.create(request).err().expect("refused");
            (error.status, error.message)
        }
    }

    fn pair(path: &str, relative: &str) -> (String, String) {
        (path.into(), relative.into())
    }

    #[test]
    fn names_are_sanitized_and_never_reused() {
        let f = fixture();
        let bidi = request("downloads", "invoice_\u{202E}gpj.exe");
        assert_eq!(
            f.create(&bidi),
            pair("Downloads/invoice_gpj.exe", "invoice_gpj.exe")
        );
        let unicode = request("downloads", "测试_ملف.txt");
        assert_eq!(
            f.create(&unicode),
            pair("Downloads/测试_ملف.txt", "测试_ملف.txt")
        );
        for expected in ["a.tar.gz", "a.tar (1).gz", "a.tar (2).gz"] {
            assert_eq!(
                f.create(&request("desktop", "a.tar.gz")).0,
                format!("Desktop/{expected}")
            );
        }
        assert_eq!(
            f.create(&request("elsewhere", "..%2F..%2Fescape")).0,
            "Downloads/escape"
        );
    }

    #[test]
    fn existing_files_and_links_are_not_written_through() {
        let f = fixture();
        let secret = f.tmp.file("secret", "keep");
        symlink(&secret, f.tmp.join("Downloads/notes")).unwrap();
        symlink(f.tmp.join("nowhere"), f.tmp.join("Downloads/notes (1)")).unwrap();
        assert_eq!(
            f.create(&request("downloads", "notes")).0,
            "Downloads/notes (2)"
        );
        assert_eq!(fs::read_to_string(secret).unwrap(), "keep");
        assert!(!f.tmp.join("nowhere").exists());
    }

    #[test]
    fn a_thousandth_copy_gets_a_unique_name() {
        let f = fixture();
        let dir = f.tmp.join("Downloads");
        fs::write(dir.join("x"), "").unwrap();
        for i in 1..=999 {
            fs::write(dir.join(format!("x ({i})")), "").unwrap();
        }
        let (_, name) = f.create(&request("downloads", "x"));
        assert!(name.ends_with("-x") && name.len() == 38, "{name}");
    }

    #[test]
    fn a_probed_folder_receives_the_file_itself() {
        let f = fixture();
        let dir = f.tmp.dir("My Folder");
        assert_eq!(
            f.error(&request("folder", "note.txt")),
            (400, "Missing destination folder.".into())
        );
        let mut upload = request("folder", "report.pdf");
        upload.destination_path = Some(dir.to_str().unwrap().replace(' ', "%20"));
        assert_eq!(
            f.error(&upload),
            (403, "Destination folder is not permitted.".into())
        );

        f.folders.register(dir.to_str().unwrap()).unwrap();
        let mut target = f.uploads.create(&upload).unwrap();
        target.file.take().unwrap().write_all(b"hello").unwrap();
        assert!(target.lease.is_some());
        assert_eq!(
            (target.path.parent(), target.relative_path.as_str()),
            (Some(&*dir), "report.pdf")
        );
        assert_eq!(fs::read(&target.path).unwrap(), b"hello");
        assert_eq!(
            fs::metadata(&target.path).unwrap().permissions().mode() & 0o777 & !0o644,
            0
        );

        upload = UploadRequest {
            filename: "sub".into(),
            is_directory: true,
            ..upload
        };
        let target = f.uploads.create(&upload).unwrap();
        assert!(target.lease.is_none() && target.path == dir.join("sub") && target.path.is_dir());
    }

    #[test]
    fn folder_uploads_keep_their_structure() {
        let f = fixture();
        f.tmp.dir("Downloads/pics");
        assert_eq!(
            f.create(&in_folder("downloads", "pics/a/1.png", "t1")).0,
            "Downloads/pics (1)/a/1.png"
        );
        assert_eq!(
            f.create(&in_folder("downloads", "pics/2%20b.png", "t1")).1,
            "pics (1)/2 b.png"
        );
        assert_eq!(
            f.create(&in_folder("downloads", "pics/1.png", "t2")).0,
            "Downloads/pics (2)/1.png"
        );
        // Without a transfer id the folder is shared with whatever is there.
        let mut loose = in_folder("downloads", "pics/1.png", "");
        assert_eq!(f.create(&loose).0, "Downloads/pics/1.png");
        loose.is_directory = true;
        loose.relative_path = Some("pics/empty/deep".into());
        assert_eq!(
            f.create(&loose),
            pair("Downloads/pics/empty/deep", "pics/empty/deep")
        );
        assert!(f.tmp.join("Downloads/pics/empty/deep").is_dir());
        // A single file is not put in a folder of its own.
        assert_eq!(
            f.create(&in_folder("downloads", "one.txt", "t3")).0,
            "Downloads/one.txt"
        );
    }

    #[test]
    fn clipboard_uploads_are_kept_apart_by_transfer() {
        let f = fixture();
        assert_eq!(
            f.create(&in_folder("clipboard", "a/b.txt", "t-1")),
            pair("Clipboard/t-1/a/b.txt", "t-1/a/b.txt")
        );
        let mut single = request("clipboard", "c.txt");
        single.transfer_id = Some("t-1".into());
        assert_eq!(f.create(&single).1, "t-1/c.txt");
        assert_eq!(f.create(&request("clipboard", "c.txt")).1, "c.txt");
    }

    #[test]
    fn bad_paths_and_ids_are_refused() {
        let f = fixture();
        for path in [
            "../x",
            "a/../../x",
            "/etc/x",
            "a%2f..%2f..%2fx",
            "a\\x",
            "a%00",
            "a/%zz",
            "..%2F%CC%81x",
        ] {
            assert_eq!(
                f.error(&in_folder("downloads", path, "t")),
                (400, "Invalid relative path.".into()),
                "{path}"
            );
        }
        for id in ["../t", "a b", &"x".repeat(49)] {
            assert_eq!(
                f.error(&in_folder("clipboard", "x", id)),
                (400, "Invalid transfer ID.".into()),
                "{id}"
            );
        }
    }

    #[test]
    fn links_inside_the_destination_are_not_followed() {
        let f = fixture();
        let outside = f.tmp.dir("outside");
        symlink(&outside, f.tmp.join("Downloads/link")).unwrap();
        f.tmp.file("Downloads/file", "");
        for path in ["link/x.txt", "file/x.txt"] {
            let mut upload = in_folder("downloads", path, "");
            assert_eq!(
                f.error(&upload),
                (400, "Invalid destination directory.".into()),
                "{path}"
            );
            upload.is_directory = true;
            assert_eq!(f.error(&upload).0, 400, "{path}");
        }
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

        symlink(&outside, f.tmp.join("Clipboard")).unwrap();
        assert_eq!(
            f.error(&request("clipboard", "x")),
            (500, "Invalid clipboard directory.".into())
        );
    }

    #[test]
    fn system_errors_become_status_500() {
        let f = fixture();
        fs::remove_dir(f.tmp.join("Desktop")).unwrap();
        let (status, message) = f.error(&request("desktop", "x"));
        assert_eq!(status, 500);
        assert!(
            !message.is_empty() && !message.contains("os error"),
            "{message}"
        );
    }

    #[test]
    fn only_old_visible_clipboard_files_are_pruned() {
        let tmp = TempDir::new();
        let kept = tmp.dir("kept");
        fs::write(kept.join("f"), "").unwrap();
        tmp.dir("old-dir/inner");
        for name in ["old", "new", ".hidden", "old-dir/inner/f"] {
            tmp.file(name, "");
        }
        symlink(&kept, tmp.join("old-link")).unwrap();
        let age = |name: &str, hours: u64| {
            let path = std::ffi::CString::new(tmp.join(name).to_str().unwrap()).unwrap();
            let then = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                - hours * 3600;
            let time = libc::timeval {
                tv_sec: then as i64,
                tv_usec: 0,
            };
            // SAFETY: a valid path, and an array of two times as `lutimes` expects.
            let result = unsafe { libc::lutimes(path.as_ptr(), [time; 2].as_ptr()) };
            assert_eq!(result, 0);
        };
        for name in ["old", ".hidden", "old-dir", "old-link"] {
            age(name, 25);
        }
        age("new", 23);
        prune_clipboard_files(&tmp);
        let mut left: Vec<_> = fs::read_dir(&*tmp)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, [".hidden", "kept", "new"]);
        assert!(kept.join("f").exists());

        // Never through a symlink standing in for the folder itself.
        age("new", 25);
        let outer = TempDir::new();
        symlink(&*tmp, outer.join("link")).unwrap();
        prune_clipboard_files(&outer.join("link"));
        assert!(tmp.join("new").exists());
    }

    #[test]
    fn default_places() {
        let places = Places::default();
        assert!(places.desktop.is_absolute() && places.downloads.is_absolute());
        assert_eq!(places.clipboard.file_name().unwrap(), "RemotaClipboard");
        let parent = fs::metadata(places.clipboard.parent().unwrap()).unwrap();
        assert_eq!(parent.permissions().mode() & 0o077, 0, "{places:?}");
    }

    /// Other users could read uploads in a shared folder, or replace them before they are pasted.
    #[test]
    fn the_environment_cannot_move_clipboard_files_to_a_shared_folder() {
        // In processes of their own, because all tests share one environment.
        for shared in ["/tmp", ""] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "transfer::uploads::tests::default_places"])
                .env("TMPDIR", shared)
                .output()
                .unwrap();
            let output = String::from_utf8_lossy(&output.stdout);
            assert!(output.contains("1 passed"), "{shared:?}: {output}");
        }
    }
}
