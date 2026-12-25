//! Registers the root input daemon with macOS. It ships inside the app bundle, as a launchd plist
//! that starts the app's own executable with `--daemon`.

use std::fmt;
use std::path::{Path, PathBuf};

use objc2::rc::Retained;
use objc2_foundation::{NSBundle, NSString};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use remota_core::{PlatformError, Result, brand};

/// File name of the daemon's plist in `Contents/Library/LaunchDaemons` of the app bundle.
pub fn daemon_plist_name() -> String {
    format!("{}.daemon.plist", brand::BUNDLE_ID)
}

pub(super) fn socket_directory() -> PathBuf {
    Path::new("/var/run").join(brand::CLI_NAME)
}

pub(super) fn socket_path() -> PathBuf {
    socket_directory().join("input.sock")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStatus {
    NotRegistered,
    Enabled,
    /// The user still has to allow it in System Settings > Login Items.
    RequiresApproval,
    NotFound,
    Unknown(isize),
}

impl fmt::Display for DaemonStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRegistered => f.write_str("notRegistered"),
            Self::Enabled => f.write_str("enabled"),
            Self::RequiresApproval => f.write_str("requiresApproval"),
            Self::NotFound => f.write_str("notFound"),
            Self::Unknown(raw) => write!(f, "unknown({raw})"),
        }
    }
}

pub fn daemon_status() -> DaemonStatus {
    // SAFETY: only reads the registration.
    match unsafe { service().status() } {
        SMAppServiceStatus::NotRegistered => DaemonStatus::NotRegistered,
        SMAppServiceStatus::Enabled => DaemonStatus::Enabled,
        SMAppServiceStatus::RequiresApproval => DaemonStatus::RequiresApproval,
        SMAppServiceStatus::NotFound => DaemonStatus::NotFound,
        SMAppServiceStatus(raw) => DaemonStatus::Unknown(raw),
    }
}

/// Registers or unregisters the daemon. Registering fails until the user allows it, with the
/// status then [`DaemonStatus::RequiresApproval`].
pub fn set_daemon_enabled(enabled: bool) -> Result<()> {
    let bundle = NSBundle::mainBundle().bundlePath().to_string();
    require_bundled_plist(Path::new(&bundle))?;
    let service = service();
    let (action, result) = if enabled {
        // SAFETY: takes no pointers.
        ("register", unsafe { service.registerAndReturnError() })
    } else {
        // SAFETY: takes no pointers.
        ("unregister", unsafe { service.unregisterAndReturnError() })
    };
    result.map_err(|error| {
        PlatformError::internal(format!(
            "macOS did not {action} the {} input daemon. {} ({}): {}",
            brand::APP_NAME,
            error.domain(),
            error.code(),
            error.localizedDescription(),
        ))
    })
}

fn service() -> Retained<SMAppService> {
    // SAFETY: the name is a valid string; nothing is registered yet.
    unsafe { SMAppService::daemonServiceWithPlistName(&NSString::from_str(&daemon_plist_name())) }
}

fn require_bundled_plist(bundle: &Path) -> Result<()> {
    let plist = bundle
        .join("Contents/Library/LaunchDaemons")
        .join(daemon_plist_name());
    if plist.is_file() {
        return Ok(());
    }
    Err(PlatformError::internal(format!(
        "The input daemon can only be set up from the signed {app} app: {plist} does not exist.",
        app = brand::APP_NAME,
        plist = plist.display(),
    )))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::test_support::TempDir;
    use super::*;

    #[test]
    fn names_follow_the_brand() {
        assert_eq!(daemon_plist_name(), "app.remota.host.daemon.plist");
        assert_eq!(socket_path(), Path::new("/var/run/remota/input.sock"));
    }

    #[test]
    fn registering_outside_the_app_bundle_is_a_clear_error() {
        let error = set_daemon_enabled(true).unwrap_err();
        assert!(
            error
                .message
                .starts_with("The input daemon can only be set up from the signed Remota app: "),
            "{error}"
        );
        assert!(
            error
                .message
                .ends_with("/app.remota.host.daemon.plist does not exist.")
        );
    }

    #[test]
    fn a_bundle_with_the_plist_passes() {
        let dir = TempDir::new("service");
        assert!(require_bundled_plist(dir.path()).is_err());
        let folder = dir.path().join("Contents/Library/LaunchDaemons");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(daemon_plist_name()), "").unwrap();
        assert!(require_bundled_plist(dir.path()).is_ok());
    }

    #[test]
    fn status_names() {
        assert_eq!(
            DaemonStatus::RequiresApproval.to_string(),
            "requiresApproval"
        );
        assert_eq!(DaemonStatus::Unknown(9).to_string(), "unknown(9)");
    }
}
