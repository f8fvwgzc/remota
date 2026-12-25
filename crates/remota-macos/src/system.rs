//! Facts about this Mac, its permissions, and keeping its display awake.

pub mod permissions;
pub mod power;

use std::ffi::CStr;
use std::sync::OnceLock;

use objc2_core_foundation::CFRetained;
use objc2_io_kit::{
    IOObjectRelease, IOServiceGetMatchingService, IOServiceMatching, kIOMainPortDefault,
};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use remota_core::traits::SystemHost;

use permissions::Permission;

const BATTERY_SERVICE: &CStr = c"AppleSmartBattery";

/// The macOS [`SystemHost`]. Everything it knows is process-wide, so copies are interchangeable.
#[derive(Debug, Clone, Copy, Default)]
pub struct MacSystem;

impl MacSystem {
    /// Asks for a permission; see [`permissions::request`].
    pub fn request_permission(&self, permission: Permission) -> bool {
        permissions::request(permission)
    }
}

impl SystemHost for MacSystem {
    fn device_name(&self) -> String {
        #[allow(deprecated)] // Only its networking half has a replacement, not the computer name.
        let host = objc2_foundation::NSHost::currentHost();
        host.localizedName()
            .map_or_else(|| "Mac".into(), |name| name.to_string())
    }

    fn device_type(&self) -> &'static str {
        static TYPE: OnceLock<&str> = OnceLock::new();
        TYPE.get_or_init(|| {
            if has_service(BATTERY_SERVICE) {
                "laptop"
            } else {
                "desktop"
            }
        })
    }

    fn screen_recording_allowed(&self) -> bool {
        permissions::granted(Permission::Screen)
    }

    fn accessibility_allowed(&self) -> bool {
        permissions::granted(Permission::Control)
    }

    fn launch_at_login(&self) -> bool {
        // SAFETY: both calls only read this app's own registration.
        unsafe { SMAppService::mainAppService().status() == SMAppServiceStatus::Enabled }
    }

    fn wake_display(&self) {
        power::wake_display(std::time::Duration::ZERO);
    }
}

fn has_service(class: &CStr) -> bool {
    // SAFETY: `class` is NUL-terminated and copied by the call; a mutable dictionary is also a
    // plain one.
    let matching = unsafe {
        IOServiceMatching(class.as_ptr()).map(|dictionary| CFRetained::cast_unchecked(dictionary))
    };
    // SAFETY: the constant is set by IOKit before any code runs; the call consumes `matching`,
    // which is a valid matching dictionary or null.
    let service = unsafe { IOServiceGetMatchingService(kIOMainPortDefault, matching) };
    if service == 0 {
        return false;
    }
    IOObjectRelease(service);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_facts_about_this_mac() {
        let system = MacSystem;
        assert!(!system.device_name().is_empty());
        assert!(["laptop", "desktop"].contains(&system.device_type()));
        assert!(!has_service(c"RemotaNoSuchService"));
    }
}
