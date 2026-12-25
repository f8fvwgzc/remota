//! `settings.json` and the per-run local key, both private to this user.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde_json::Value;

use crate::brand;
use crate::direct::{DirectNetworkConfig, constant_time_eq};
use crate::json::{self as object, Object};

fn random_hex(byte_count: usize) -> io::Result<String> {
    let mut bytes = vec![0u8; byte_count];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// This user's home folder. Not `$HOME`: `sudo` keeps the caller's, and root would then replace the
/// caller's files with its own.
fn home_dir() -> Option<PathBuf> {
    let mut entry = MaybeUninit::<libc::passwd>::uninit();
    let mut strings = [0; 4096];
    let mut found = std::ptr::null_mut();
    // SAFETY: the pointers are valid for the call, and the length is that of `strings`.
    let status = unsafe {
        libc::getpwuid_r(
            effective_uid(),
            entry.as_mut_ptr(),
            strings.as_mut_ptr(),
            strings.len(),
            &mut found,
        )
    };
    if status != 0 || found.is_null() {
        return None;
    }
    // SAFETY: `found` points to the filled-in `entry`, whose text is in `strings`.
    let home = unsafe { CStr::from_ptr((*found).pw_dir) };
    Some(PathBuf::from(OsStr::from_bytes(home.to_bytes()))).filter(|home| home.is_absolute())
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("/"))
}

/// `path` with `suffix` added to the file name.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

fn is_temp_dir(dir: &Path) -> bool {
    fs::canonicalize(dir).ok() == fs::canonicalize(std::env::temp_dir()).ok()
}

/// Writes through a private temporary file and a rename, so readers never see a partial file.
fn write_atomic_private(data: &[u8], path: &Path) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = parent(path).join(format!(".{name}.{}.tmp", random_hex(16)?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    let written = file
        .set_permissions(fs::Permissions::from_mode(0o600))
        .and_then(|()| file.write_all(data))
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Holds an exclusive `flock` until dropped (closing the file releases it).
struct FileLock {
    _file: File,
}

impl FileLock {
    /// Waits for the lock file that goes with `path`, which must be a file of ours.
    fn acquire(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(beside(path, ".lock"))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != effective_uid() {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        loop {
            // SAFETY: the descriptor is open for as long as `file` lives.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Self { _file: file });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

/// The settings file. Reads and writes in this process are serialised, and changes also with those
/// of the command line, which runs in a process of its own.
#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
}

static SETTINGS_LOCK: Mutex<()> = Mutex::new(());

impl Default for SettingsStore {
    fn default() -> Self {
        Self::at(Self::default_path())
    }
}

impl SettingsStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn default_path() -> PathBuf {
        if let Some(path) = std::env::var_os(brand::SETTINGS_PATH_ENV).filter(|p| !p.is_empty()) {
            let path = PathBuf::from(path);
            return std::path::absolute(&path).unwrap_or(path);
        }
        let home = home_dir()
            .or_else(std::env::home_dir)
            .unwrap_or_else(|| "/".into());
        home.join("Library/Application Support")
            .join(brand::APP_NAME)
            .join("settings.json")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The whole settings object, empty when the file is missing or damaged.
    pub fn read(&self) -> Object {
        let _guard = SETTINGS_LOCK.lock();
        self.load().unwrap_or_default()
    }

    pub fn update(&self, mutate: impl FnOnce(&mut Object)) -> io::Result<()> {
        self.try_update(|root| {
            mutate(root);
            Ok(())
        })
    }

    /// Saves nothing when `mutate` fails.
    fn try_update<T, E: From<io::Error>>(
        &self,
        mutate: impl FnOnce(&mut Object) -> Result<T, E>,
    ) -> Result<T, E> {
        let _guard = SETTINGS_LOCK.lock();
        create_private_dir(parent(&self.path))?;
        // Saving matters more than the unlikely clash with another process.
        let _lock = FileLock::acquire(&self.path).ok();
        let (mut root, damage) = match self.load() {
            Ok(root) => (root, None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Object::new(), None),
            Err(error) => (Object::new(), Some(error)),
        };
        let result = mutate(&mut root)?;
        if let Some(error) = damage {
            self.set_aside(error)?;
        }
        // serde_json keeps object keys sorted, so the file diffs cleanly.
        let text = serde_json::to_string_pretty(&Value::Object(root)).map_err(io::Error::other)?;
        write_atomic_private(text.as_bytes(), &self.path)?;
        Ok(result)
    }

    fn load(&self) -> io::Result<Object> {
        self.repair_permissions();
        object::decode(&fs::read(&self.path)?)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.message))
    }

    /// Keeps settings that are damaged or not readable as a copy, because the next save starts
    /// from nothing. Any other error may pass, so it is returned and the file stays.
    fn set_aside(&self, error: io::Error) -> io::Result<()> {
        match error.kind() {
            io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied => {
                fs::rename(&self.path, beside(&self.path, ".unreadable"))
            }
            _ => Err(error),
        }
    }

    fn repair_permissions(&self) {
        let uid = effective_uid();
        let tighten = |path: &Path, want_dir: bool, mode: u32| {
            let Ok(meta) = fs::symlink_metadata(path) else {
                return;
            };
            let right_kind = if want_dir {
                meta.is_dir()
            } else {
                meta.is_file()
            };
            if right_kind && meta.uid() == uid && meta.mode() & 0o777 != mode {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
            }
        };
        let dir = parent(&self.path);
        if !is_temp_dir(dir) {
            tighten(dir, true, 0o700);
        }
        tighten(&self.path, false, 0o600);
    }

    /// LAN mode settings. On a first run it is on exactly when Tailscale is not installed.
    pub fn load_direct(&self, tailscale_installed: impl FnOnce() -> bool) -> DirectNetworkConfig {
        direct_from(&self.read(), tailscale_installed)
    }

    /// Changes the saved LAN mode settings in one step, so that no other process can change them in
    /// between. Saves nothing when `change` fails.
    pub fn change_direct<E: From<io::Error>>(
        &self,
        tailscale_installed: bool,
        change: impl FnOnce(&mut DirectNetworkConfig) -> Result<(), E>,
    ) -> Result<DirectNetworkConfig, E> {
        self.try_update(|root| {
            let mut config = direct_from(root, || tailscale_installed);
            change(&mut config)?;
            root.insert("directNetwork".into(), config.to_value());
            Ok(config)
        })
    }

    pub fn save_direct(&self, config: &DirectNetworkConfig) -> io::Result<()> {
        self.update(|root| {
            root.insert("directNetwork".into(), config.to_value());
        })
    }
}

fn direct_from(root: &Object, tailscale_installed: impl FnOnce() -> bool) -> DirectNetworkConfig {
    if let Some(saved) = root.get("directNetwork").and_then(Value::as_object) {
        if let Some(mut config) = DirectNetworkConfig::from_object(saved) {
            if config.port == 0 {
                config.port = brand::DEFAULT_DIRECT_PORT;
            }
            return config;
        }
        if let Some(enabled) = object::bool(saved, "enabled") {
            let port = object::int(saved, "port")
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p != 0)
                .unwrap_or(brand::DEFAULT_DIRECT_PORT);
            let token = object::string(saved, "token")
                .unwrap_or_default()
                .to_owned();
            return DirectNetworkConfig {
                enabled,
                port,
                token,
            };
        }
    }
    DirectNetworkConfig {
        enabled: !tailscale_installed(),
        ..Default::default()
    }
}

/// The secret that lets this user's CLI use local-only API calls while the app is running.
#[derive(Debug, Clone)]
pub struct LocalKeyStore {
    path: PathBuf,
}

const KEY_BYTES: usize = 32;

impl Default for LocalKeyStore {
    fn default() -> Self {
        Self::at(parent(&SettingsStore::default_path()).join("local.key"))
    }
}

impl LocalKeyStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn generate_key() -> io::Result<String> {
        random_hex(KEY_BYTES)
    }

    pub fn is_valid_key(key: &str) -> bool {
        key.len() == KEY_BYTES * 2 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// The folder must be ours, or a root-owned sticky folder such as `/tmp`.
    fn trusted_dir(meta: &fs::Metadata, uid: u32) -> bool {
        meta.is_dir()
            && (meta.uid() == uid
                || (meta.uid() == 0 && meta.mode() & u32::from(libc::S_ISVTX) != 0))
    }

    fn lock(&self, create_dir: bool) -> io::Result<FileLock> {
        let dir = parent(&self.path);
        if create_dir {
            create_private_dir(dir)?;
        }
        let uid = effective_uid();
        let meta = fs::symlink_metadata(dir)?;
        if !Self::trusted_dir(&meta, uid) {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        if create_dir && meta.uid() == uid && !is_temp_dir(dir) && meta.mode() & 0o777 != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        FileLock::acquire(&self.path)
    }

    pub fn write(&self, key: &str) -> io::Result<()> {
        if !Self::is_valid_key(key) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let _lock = self.lock(true)?;
        write_atomic_private(format!("{key}\n").as_bytes(), &self.path)
    }

    /// `None` unless the file is a private regular file of ours holding a well-formed key.
    pub fn read(&self) -> Option<String> {
        let uid = effective_uid();
        let dir = fs::symlink_metadata(parent(&self.path)).ok()?;
        if !Self::trusted_dir(&dir, uid) {
            return None;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
            .ok()?;
        let meta = file.metadata().ok()?;
        let private = meta.is_file() && meta.uid() == uid && meta.mode() & 0o077 == 0;
        if !private || !(1..=256).contains(&meta.len()) {
            return None;
        }
        let mut text = String::new();
        file.take(256).read_to_string(&mut text).ok()?;
        let key = text.trim();
        Self::is_valid_key(key).then(|| key.to_owned())
    }

    /// Removes the key, but only if it is still `expected` (a newer run may have replaced it).
    pub fn remove(&self, expected: Option<&str>) {
        let Ok(_lock) = self.lock(false) else { return };
        if let Some(expected) = expected
            && !self
                .read()
                .is_some_and(|current| constant_time_eq(&current, expected))
        {
            return;
        }
        if let Ok(path) = CString::new(self.path.as_os_str().as_bytes()) {
            // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
            unsafe { libc::unlink(path.as_ptr()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("remota-core-{}", random_hex(8).unwrap()));
            create_private_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn direct_settings_round_trip_and_keep_other_keys() {
        let dir = TempDir::new();
        let store = SettingsStore::at(dir.0.join("nested/settings.json"));
        store
            .update(|root| drop(root.insert("other".into(), 1.into())))
            .unwrap();
        let config = DirectNetworkConfig {
            enabled: true,
            port: 7444,
            token: "A1B2C3".into(),
        };
        store.save_direct(&config).unwrap();
        assert_eq!(store.load_direct(|| panic!("settings exist")), config);
        assert_eq!(store.read()["other"], 1);
        assert_eq!(
            (mode(store.path()), mode(parent(store.path()))),
            (0o600, 0o700)
        );
    }

    #[test]
    fn first_run_turns_lan_mode_on_only_without_tailscale() {
        let dir = TempDir::new();
        let store = SettingsStore::at(dir.0.join("settings.json"));
        assert!(store.load_direct(|| false).enabled);
        assert!(!store.load_direct(|| true).enabled);
    }

    #[test]
    fn partial_and_damaged_settings_fall_back() {
        let dir = TempDir::new();
        let store = SettingsStore::at(dir.0.join("settings.json"));
        fs::write(
            store.path(),
            r#"{"directNetwork":{"enabled":true,"port":99999}}"#,
        )
        .unwrap();
        let config = store.load_direct(|| true);
        assert_eq!(
            (config.enabled, config.port, config.token.as_str()),
            (true, 7444, "")
        );
        fs::write(store.path(), "not json").unwrap();
        assert!(store.read().is_empty());
    }

    /// `sudo` keeps the caller's `$HOME`, and root must not replace the caller's settings.
    #[test]
    fn the_environment_does_not_choose_the_home_folder() {
        const ELSEWHERE: &str = "/var/empty";
        if std::env::var_os("HOME").is_some_and(|home| home == ELSEWHERE) {
            for path in [SettingsStore::default().path, LocalKeyStore::default().path] {
                assert!(!path.starts_with(ELSEWHERE), "{path:?}");
                assert!(path.is_absolute(), "{path:?}");
            }
            return;
        }
        // In a process of its own, because all tests share one environment.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "settings::tests::the_environment_does_not_choose_the_home_folder",
            ])
            .env("HOME", ELSEWHERE)
            .env_remove(brand::SETTINGS_PATH_ENV)
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&output.stdout);
        assert!(output.contains("1 passed"), "{output}");
    }

    #[test]
    fn changing_lan_settings_starts_from_what_another_process_just_saved() {
        let dir = TempDir::new();
        let store = SettingsStore::at(dir.0.join("settings.json"));
        store.save_direct(&DirectNetworkConfig::default()).unwrap();
        std::thread::scope(|scope| {
            let theirs = FileLock::acquire(store.path()).unwrap();
            let ours = scope.spawn(|| {
                store.change_direct(false, |config| {
                    config.token = "NEWNEW".into();
                    io::Result::Ok(())
                })
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            let saved = br#"{"directNetwork":{"enabled":true,"port":8000,"token":"A1B2C3"}}"#;
            write_atomic_private(saved, store.path()).unwrap();
            drop(theirs);
            ours.join().unwrap().unwrap();
        });
        let saved = store.load_direct(|| false);
        assert_eq!((saved.port, saved.token.as_str()), (8000, "NEWNEW"));
    }

    #[test]
    fn a_refused_change_leaves_the_file_alone() {
        let dir = TempDir::new();
        let store = SettingsStore::at(dir.0.join("settings.json"));
        for text in [r#"{"other":1}"#, "damaged"] {
            fs::write(store.path(), text).unwrap();
            let refuse = |_: &mut DirectNetworkConfig| Err(io::Error::other("no"));
            assert!(store.change_direct(false, refuse).is_err());
            assert_eq!(fs::read_to_string(store.path()).unwrap(), text);
        }
    }

    #[test]
    fn a_relative_settings_path_is_made_absolute() {
        const NAME: &str = "settings.json";
        if std::env::var_os(brand::SETTINGS_PATH_ENV).is_some_and(|path| path == NAME) {
            assert!(SettingsStore::default().path.is_absolute());
            return;
        }
        // In a process of its own, because all tests share one environment.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "settings::tests::a_relative_settings_path_is_made_absolute",
            ])
            .env(brand::SETTINGS_PATH_ENV, NAME)
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&output.stdout);
        assert!(output.contains("1 passed"), "{output}");
    }

    #[test]
    fn saving_keeps_a_copy_of_damaged_settings() {
        let dir = TempDir::new();
        let store = SettingsStore::at(dir.0.join("settings.json"));
        let copy = dir.0.join("settings.json.unreadable");
        let save = |key: &str| store.update(|root| drop(root.insert(key.into(), 1.into())));
        save("first").unwrap();
        save("second").unwrap();
        assert!(!copy.exists());

        let damaged = r#"{"directNetwork":{"token":"A1B2C3""#;
        fs::write(store.path(), damaged).unwrap();
        save("third").unwrap();
        save("fourth").unwrap();
        assert_eq!(store.read().len(), 2);
        assert_eq!(fs::read_to_string(&copy).unwrap(), damaged);
        assert_eq!(mode(&copy), 0o600);
    }

    /// The command line saves from a process of its own while the app is running.
    #[test]
    fn saving_waits_for_another_process_to_finish() {
        let dir = TempDir::new();
        let store = SettingsStore::at(dir.0.join("settings.json"));
        std::thread::scope(|scope| {
            let theirs = FileLock::acquire(store.path()).unwrap();
            let ours =
                scope.spawn(|| store.update(|root| drop(root.insert("ours".into(), 1.into()))));
            std::thread::sleep(std::time::Duration::from_millis(100));
            write_atomic_private(br#"{"theirs":1}"#, store.path()).unwrap();
            drop(theirs);
            ours.join().unwrap().unwrap();
        });
        assert_eq!(store.read().keys().collect::<Vec<_>>(), ["ours", "theirs"]);
        assert_eq!(mode(&dir.0.join("settings.json.lock")), 0o600);
    }

    #[test]
    fn key_is_private_and_only_removed_by_its_owner() {
        let dir = TempDir::new();
        let store = LocalKeyStore::at(dir.0.join("local.key"));
        let key = LocalKeyStore::generate_key().unwrap();
        store.write(&key).unwrap();
        assert_eq!(
            (store.read(), mode(&store.path)),
            (Some(key.clone()), 0o600)
        );
        store.remove(Some(&LocalKeyStore::generate_key().unwrap()));
        assert!(store.read().is_some());
        store.remove(Some(&key));
        assert!(store.read().is_none());
    }

    #[test]
    fn readable_or_linked_keys_are_refused() {
        let dir = TempDir::new();
        let store = LocalKeyStore::at(dir.0.join("local.key"));
        store
            .write(&LocalKeyStore::generate_key().unwrap())
            .unwrap();
        fs::set_permissions(&store.path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.read().is_none());
        fs::set_permissions(&store.path, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.0.join("link.key");
        std::os::unix::fs::symlink(&store.path, &link).unwrap();
        assert!(LocalKeyStore::at(link).read().is_none());
        assert!(store.write("short").is_err());
    }
}
