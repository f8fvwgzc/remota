//! Starting Remota at login.

use objc2_foundation::{NSUserDefaults, ns_string};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use remota_ui::{ServiceError, ServiceStatus};

pub fn status() -> ServiceStatus {
    // SAFETY: both calls only read; the class exists on every supported macOS.
    match unsafe { SMAppService::mainAppService().status() } {
        SMAppServiceStatus::NotRegistered => ServiceStatus::NotRegistered,
        SMAppServiceStatus::Enabled => ServiceStatus::Enabled,
        SMAppServiceStatus::RequiresApproval => ServiceStatus::RequiresApproval,
        SMAppServiceStatus::NotFound => ServiceStatus::NotFound,
        other => ServiceStatus::Unknown(other.0),
    }
}

pub fn set_enabled(enabled: bool) -> Result<(), ServiceError> {
    // SAFETY: registers or removes this app itself; the calls have no other preconditions.
    let result = unsafe {
        let service = SMAppService::mainAppService();
        if enabled {
            service.registerAndReturnError()
        } else {
            service.unregisterAndReturnError()
        }
    };
    result.map_err(|error| ServiceError {
        domain: error.domain().to_string(),
        code: error.code(),
        message: error.localizedDescription().to_string(),
    })
}

pub fn open_settings() {
    // SAFETY: opens System Settings; no preconditions.
    unsafe { SMAppService::openSystemSettingsLoginItems() };
}

/// Turns it on at the very first start; after that the choice is the user's.
pub fn enable_once() {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = ns_string!("ConfiguredLoginItem");
    if defaults.boolForKey(key) {
        return;
    }
    let already = matches!(
        status(),
        ServiceStatus::Enabled | ServiceStatus::RequiresApproval
    );
    match if already { Ok(()) } else { set_enabled(true) } {
        Ok(()) => defaults.setBool_forKey(true, key),
        Err(error) => log::warn!("Login item: {error}"),
    }
}
