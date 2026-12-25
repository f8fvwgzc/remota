//! Remembers which folders uploads may go to, and what each upload's top folder was renamed to.

use std::collections::HashMap;
use std::fs::DirBuilder;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use remota_core::traits::UploadLease;
use remota_core::{PlatformError, Result, clock};

use super::paths;

const MAX_PROBED_FOLDERS: usize = 64;
const PROBED_FOLDER_TTL: f64 = 15.0 * 60.0;
const MAX_RESERVATIONS: usize = 4096;
const RESERVATION_TTL: f64 = 60.0 * 60.0;
const MAX_FOLDER_BYTES: usize = 2048;

struct ProbedFolder {
    expires_at: f64,
    /// Uploads in progress; the folder does not expire while there are any.
    leases: usize,
}

struct Reservation {
    resolved: String,
    last_used: f64,
}

#[derive(Default)]
struct State {
    probed: HashMap<String, ProbedFolder>,
    reservations: HashMap<String, Reservation>,
}

/// Seconds. Wall-clock time, so entries also expire while the machine sleeps.
type Clock = Box<dyn Fn() -> f64 + Send + Sync>;

pub struct Folders {
    now: Clock,
    state: Mutex<State>,
}

impl Default for Folders {
    fn default() -> Self {
        Self::with_clock(Box::new(clock::unix_seconds))
    }
}

/// Keeps a folder on the allow-list until dropped.
pub struct FolderLease {
    folders: Arc<Folders>,
    path: String,
}

impl UploadLease for FolderLease {}

impl Drop for FolderLease {
    fn drop(&mut self) {
        let expires_at = (self.folders.now)() + PROBED_FOLDER_TTL;
        if let Some(folder) = self.folders.state.lock().probed.get_mut(&self.path) {
            folder.leases = folder.leases.saturating_sub(1);
            folder.expires_at = expires_at;
        }
    }
}

fn invalid_folder() -> PlatformError {
    PlatformError::new("Invalid destination folder.", 400)
}

fn cannot_reserve() -> PlatformError {
    PlatformError::internal("Could not reserve destination directory.")
}

impl Folders {
    pub fn with_clock(now: Clock) -> Self {
        Self {
            now,
            state: Mutex::default(),
        }
    }

    /// Allows uploads into a folder the drop probe just returned.
    pub fn register(&self, path: &str) -> Option<String> {
        if !path.starts_with('/')
            || paths::has_parent_component(path)
            || !paths::is_real_dir(Path::new(path))
        {
            return None;
        }
        let canonical = paths::canonical(path)?;
        if !paths::is_real_dir(Path::new(&canonical)) || !paths::is_writable(Path::new(&canonical))
        {
            return None;
        }
        let now = (self.now)();
        self.state.lock().allow(&canonical, now);
        Some(canonical)
    }

    /// Checks a percent-encoded destination folder. Only a real, writable folder that a recent
    /// probe returned is accepted.
    pub fn lease(self: &Arc<Self>, encoded: &str) -> Result<(String, FolderLease)> {
        let path = paths::percent_decode(encoded).ok_or_else(invalid_folder)?;
        let well_formed = path.len() <= MAX_FOLDER_BYTES
            && path.starts_with('/')
            && !path.contains('\\')
            && !paths::has_parent_component(&path)
            && !paths::has_control_bytes(&path);
        // Without its trailing slash, a symlink is seen as one.
        let trimmed = path
            .strip_suffix('/')
            .filter(|p| !p.is_empty())
            .unwrap_or(&path);
        if !well_formed || !paths::is_real_dir(Path::new(trimmed)) {
            return Err(invalid_folder());
        }
        let not_writable = || PlatformError::new("Destination folder is not writable.", 403);
        let canonical = paths::canonical(trimmed).ok_or_else(not_writable)?;
        if !paths::is_real_dir(Path::new(&canonical)) || !paths::is_writable(Path::new(&canonical))
        {
            return Err(not_writable());
        }
        let now = (self.now)();
        match self.state.lock().probed.get_mut(&canonical) {
            Some(folder) if folder.leases > 0 || folder.expires_at > now => {
                folder.expires_at = now + PROBED_FOLDER_TTL;
                folder.leases += 1;
            }
            _ => {
                return Err(PlatformError::new(
                    "Destination folder is not permitted.",
                    403,
                ));
            }
        }
        Ok((
            canonical.clone(),
            FolderLease {
                folders: self.clone(),
                path: canonical,
            },
        ))
    }

    /// Creates the top folder of a folder upload, as `name (1)` and so on when taken. Every file of
    /// the same transfer gets the same answer.
    pub fn reserve_top_dir(
        &self,
        base: &Path,
        destination: &str,
        transfer_id: &str,
        name: &str,
    ) -> Result<String> {
        let key = [destination, transfer_id, name].join("\u{1F}");
        let now = (self.now)();
        // Held while creating, so that two files of one transfer cannot both create the folder.
        let mut state = self.state.lock();
        if let Some(existing) = state.reservations.get_mut(&key) {
            if now - existing.last_used <= RESERVATION_TTL {
                existing.last_used = now;
                return Ok(existing.resolved.clone());
            }
            state.reservations.remove(&key);
        }
        let resolved = create_numbered_dir(base, name)?;
        state.make_room_for_reservation(now);
        state.reservations.insert(
            key,
            Reservation {
                resolved: resolved.clone(),
                last_used: now,
            },
        );
        Ok(resolved)
    }
}

impl State {
    fn allow(&mut self, path: &str, now: f64) {
        if self.probed.len() >= MAX_PROBED_FOLDERS {
            self.probed
                .retain(|_, folder| folder.leases > 0 || folder.expires_at > now);
        }
        while self.probed.len() >= MAX_PROBED_FOLDERS {
            let idle = self.probed.iter().filter(|(_, folder)| folder.leases == 0);
            let Some(oldest) = oldest_key(idle.map(|(path, folder)| (path, folder.expires_at)))
            else {
                break;
            };
            self.probed.remove(&oldest);
        }
        let expires_at = now + PROBED_FOLDER_TTL;
        self.probed
            .entry(path.to_owned())
            .and_modify(|folder| folder.expires_at = expires_at)
            .or_insert(ProbedFolder {
                expires_at,
                leases: 0,
            });
    }

    fn make_room_for_reservation(&mut self, now: f64) {
        if self.reservations.len() >= MAX_RESERVATIONS {
            self.reservations
                .retain(|_, entry| entry.last_used >= now - RESERVATION_TTL);
        }
        while self.reservations.len() >= MAX_RESERVATIONS {
            let Some(oldest) = oldest_key(
                self.reservations
                    .iter()
                    .map(|(key, entry)| (key, entry.last_used)),
            ) else {
                break;
            };
            self.reservations.remove(&oldest);
        }
    }
}

fn oldest_key<'a>(entries: impl Iterator<Item = (&'a String, f64)>) -> Option<String> {
    entries
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(key, _)| key.clone())
}

fn create_numbered_dir(base: &Path, name: &str) -> Result<String> {
    let numbered = (1..=999).map(|i| format!("{name} ({i})"));
    for candidate in std::iter::once(name.to_owned()).chain(numbered) {
        match DirBuilder::new()
            .mode(0o755)
            .create(paths::child(base, &candidate))
        {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(cannot_reserve()),
        }
    }
    Err(cannot_reserve())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::super::paths::testing::TempDir;
    use super::*;

    fn folders_at(seconds: &Arc<AtomicU64>) -> Arc<Folders> {
        let seconds = seconds.clone();
        Arc::new(Folders::with_clock(Box::new(move || {
            seconds.load(Ordering::Relaxed) as f64
        })))
    }

    fn text(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    fn status(result: Result<(String, FolderLease)>) -> u16 {
        result
            .map(|(path, _)| panic!("{path} was accepted"))
            .unwrap_or_else(|error| error.status)
    }

    #[test]
    fn only_a_probed_folder_is_accepted() {
        let tmp = TempDir::new();
        let (projects, unprobed) = (tmp.dir("Projects"), tmp.dir("Unprobed"));
        let link = tmp.join("link-to-projects");
        symlink(&projects, &link).unwrap();
        let folders = Arc::new(Folders::default());

        let home = std::env::home_dir().unwrap();
        for folder in [&home, &projects, &unprobed] {
            assert_eq!(status(folders.lease(text(folder))), 403);
        }

        assert_eq!(
            folders.register(text(&projects)).as_deref(),
            Some(text(&projects))
        );
        assert_eq!(folders.lease(text(&projects)).unwrap().0, text(&projects));
        assert_eq!(
            folders.lease(&format!("{}/", text(&projects))).unwrap().0,
            text(&projects)
        );
        assert_eq!(status(folders.lease(text(&unprobed))), 403);
        // Neither the parent nor a child of a probed folder is allowed.
        assert_eq!(status(folders.lease(text(&tmp))), 403);
        assert_eq!(status(folders.lease(text(&tmp.dir("Projects/inner")))), 403);

        let root = text(&tmp);
        for bad in [
            format!("{root}/Projects/../Projects"),
            format!("{root}/Projects/%2e%2e/Projects"),
            "relative/path".into(),
            text(&link).into(),
            format!("{}/", text(&link)),
            format!("{root}/does-not-exist"),
            format!("{root}/Projects%00"),
            format!("{root}/Projects%0A"),
            format!("{root}\\Projects"),
            format!("{root}/%zz"),
            format!("{root}/{}", "a/".repeat(1100)),
            String::new(),
        ] {
            assert_eq!(status(folders.lease(&bad)), 400, "{bad}");
        }
    }

    #[test]
    fn only_real_writable_folders_are_registered() {
        let tmp = TempDir::new();
        let real = tmp.dir("real");
        let link = tmp.join("link");
        symlink(&real, &link).unwrap();
        let file = tmp.file("file", "");
        let read_only = tmp.dir("read-only");
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o555)).unwrap();
        let folders = Folders::default();
        for bad in [
            "",
            "relative",
            text(&link),
            text(&file),
            text(&read_only),
            "/tmp",
        ] {
            assert_eq!(folders.register(bad), None, "{bad}");
        }
        assert_eq!(folders.register(&format!("{}/../real", text(&real))), None);
        // A folder behind a linked parent is registered under its real path.
        let inner = tmp.dir("real/inner");
        assert_eq!(
            folders
                .register(&format!("{}/inner", text(&link)))
                .as_deref(),
            Some(text(&inner))
        );
    }

    #[test]
    fn permission_expires_unless_an_upload_is_running() {
        let tmp = TempDir::new();
        let seconds = Arc::new(AtomicU64::new(1000));
        let folders = folders_at(&seconds);
        folders.register(text(&tmp)).unwrap();

        seconds.fetch_add(899, Ordering::Relaxed);
        let (_, lease) = folders.lease(text(&tmp)).unwrap();
        seconds.fetch_add(5000, Ordering::Relaxed);
        drop(folders.lease(text(&tmp)).expect("held by the first lease"));
        seconds.fetch_add(5000, Ordering::Relaxed);
        drop(lease);
        // The quarter of an hour starts again when the last upload finishes.
        seconds.fetch_add(899, Ordering::Relaxed);
        drop(folders.lease(text(&tmp)).unwrap());
        seconds.fetch_add(900, Ordering::Relaxed);
        assert_eq!(status(folders.lease(text(&tmp))), 403);
    }

    #[test]
    fn the_oldest_idle_folders_are_forgotten() {
        let mut state = State::default();
        for i in 0..MAX_PROBED_FOLDERS {
            state.allow(&format!("/{i}"), i as f64);
        }
        state.probed.get_mut("/0").unwrap().leases = 1;
        state.allow("/new", 100.0);
        assert_eq!(state.probed.len(), MAX_PROBED_FOLDERS);
        assert!(state.probed.contains_key("/0") && !state.probed.contains_key("/1"));
        // Expired ones go first, all at once.
        state.allow("/newer", PROBED_FOLDER_TTL + 40.0);
        assert!(state.probed.contains_key("/41") && !state.probed.contains_key("/40"));
        // Folders in use are kept even over the limit.
        let mut busy = State::default();
        for i in 0..=MAX_PROBED_FOLDERS {
            busy.allow(&format!("/{i}"), 0.0);
            busy.probed.get_mut(&format!("/{i}")).unwrap().leases = 1;
        }
        assert_eq!(busy.probed.len(), MAX_PROBED_FOLDERS + 1);
    }

    #[test]
    fn one_transfer_keeps_its_top_folder() {
        let tmp = TempDir::new();
        let seconds = Arc::new(AtomicU64::new(1000));
        let folders = folders_at(&seconds);
        let reserve = |id: &str| {
            folders
                .reserve_top_dir(&tmp, "downloads", id, "photos")
                .unwrap()
        };
        assert_eq!(
            (reserve("a").as_str(), reserve("a").as_str()),
            ("photos", "photos")
        );
        assert_eq!(
            (reserve("b").as_str(), reserve("b").as_str()),
            ("photos (1)", "photos (1)")
        );
        assert_eq!(
            folders
                .reserve_top_dir(&tmp, "desktop", "a", "photos")
                .unwrap(),
            "photos (2)"
        );
        assert!(tmp.join("photos (2)").is_dir());
        seconds.fetch_add(3600, Ordering::Relaxed);
        assert_eq!(reserve("a"), "photos");
        seconds.fetch_add(3601, Ordering::Relaxed);
        assert_eq!(reserve("a"), "photos (3)");
        let error = folders
            .reserve_top_dir(&tmp.join("missing"), "downloads", "a", "x")
            .unwrap_err();
        assert_eq!(
            (error.status, error.message.as_str()),
            (500, "Could not reserve destination directory.")
        );
    }

    #[test]
    fn reservations_are_limited() {
        let mut state = State::default();
        for i in 0..MAX_RESERVATIONS {
            state.reservations.insert(
                i.to_string(),
                Reservation {
                    resolved: String::new(),
                    last_used: i as f64,
                },
            );
        }
        state.make_room_for_reservation(100.0);
        assert_eq!(state.reservations.len(), MAX_RESERVATIONS - 1);
        assert!(!state.reservations.contains_key("0"));
    }
}
