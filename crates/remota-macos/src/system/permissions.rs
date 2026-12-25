//! Screen Recording and Accessibility permissions.

use block2::RcBlock;
use objc2_app_kit::NSWorkspace;
use objc2_application_services::{
    AXIsProcessTrusted, AXIsProcessTrustedWithOptions, kAXTrustedCheckOptionPrompt,
};
use objc2_core_foundation::{CFBoolean, CFDictionary};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_foundation::{NSString, NSURL, NSUserDefaults};
use objc2_screen_capture_kit::SCShareableContent;
use remota_core::brand;

use crate::main_thread;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    /// Screen Recording.
    Screen,
    /// Accessibility, for controlling the mouse and keyboard.
    Control,
}

impl Permission {
    /// `screen` or `control`, the names the UI uses.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "screen" => Some(Self::Screen),
            "control" => Some(Self::Control),
            _ => None,
        }
    }

    fn prompted_key(self) -> String {
        let name = match self {
            Self::Screen => "screen",
            Self::Control => "control",
        };
        format!("{}.{name}PermissionPrompted", brand::APP_NAME)
    }

    fn settings_url(self) -> &'static str {
        match self {
            Self::Screen => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            Self::Control => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
        }
    }
}

/// The current state, read without prompting.
pub fn granted(permission: Permission) -> bool {
    match permission {
        Permission::Screen => CGPreflightScreenCaptureAccess(),
        // SAFETY: has no preconditions.
        Permission::Control => unsafe { AXIsProcessTrusted() },
    }
}

/// Shows the system prompt the first time and opens System Settings after that. Returns whether
/// the permission is granted now.
pub fn request(permission: Permission) -> bool {
    main_thread::run_sync(|_| request_with(&MacPrompter, permission))
}

/// The calls that prompt or change something, replaced in tests.
trait Prompter {
    fn granted(&self, permission: Permission) -> bool;
    fn already_prompted(&self, permission: Permission) -> bool;
    fn remember_prompt(&self, permission: Permission);
    /// Adds the app to the list in System Settings.
    fn register_for_capture(&self);
    fn prompt(&self, permission: Permission) -> bool;
    fn open_settings(&self, permission: Permission);
}

fn request_with(prompter: &impl Prompter, permission: Permission) -> bool {
    if prompter.granted(permission) {
        return true;
    }
    if permission == Permission::Screen {
        prompter.register_for_capture();
    }
    if !prompter.already_prompted(permission) {
        prompter.remember_prompt(permission);
        return prompter.prompt(permission);
    }
    prompter.open_settings(permission);
    false
}

struct MacPrompter;

impl Prompter for MacPrompter {
    fn granted(&self, permission: Permission) -> bool {
        granted(permission)
    }

    fn already_prompted(&self, permission: Permission) -> bool {
        let key = NSString::from_str(&permission.prompted_key());
        NSUserDefaults::standardUserDefaults().boolForKey(&key)
    }

    fn remember_prompt(&self, permission: Permission) {
        let key = NSString::from_str(&permission.prompted_key());
        NSUserDefaults::standardUserDefaults().setBool_forKey(true, &key);
    }

    fn register_for_capture(&self) {
        let ignore = RcBlock::new(|_, _| {});
        // SAFETY: the block takes the documented arguments and is copied by the call.
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                false, true, &ignore,
            );
        }
    }

    fn prompt(&self, permission: Permission) -> bool {
        match permission {
            Permission::Screen => CGRequestScreenCaptureAccess(),
            Permission::Control => {
                // SAFETY: a constant string exported by the framework.
                let key = unsafe { kAXTrustedCheckOptionPrompt };
                let options = CFDictionary::from_slices(&[key], &[CFBoolean::new(true)]);
                // SAFETY: the option takes a boolean value.
                unsafe { AXIsProcessTrustedWithOptions(Some(options.as_opaque())) }
            }
        }
    }

    fn open_settings(&self, permission: Permission) {
        let url = NSString::from_str(permission.settings_url());
        if let Some(url) = NSURL::URLWithString(&url) {
            NSWorkspace::sharedWorkspace().openURL(&url);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    #[derive(Default)]
    struct Fake {
        granted: bool,
        prompted: Cell<bool>,
        calls: RefCell<Vec<&'static str>>,
    }

    impl Prompter for Fake {
        fn granted(&self, _: Permission) -> bool {
            self.granted
        }
        fn already_prompted(&self, _: Permission) -> bool {
            self.prompted.get()
        }
        fn remember_prompt(&self, _: Permission) {
            self.prompted.set(true);
        }
        fn register_for_capture(&self) {
            self.calls.borrow_mut().push("register");
        }
        fn prompt(&self, _: Permission) -> bool {
            self.calls.borrow_mut().push("prompt");
            false
        }
        fn open_settings(&self, _: Permission) {
            self.calls.borrow_mut().push("settings");
        }
    }

    #[test]
    fn prompts_once_then_opens_settings() {
        let fake = Fake::default();
        assert!(!request_with(&fake, Permission::Screen));
        assert!(!request_with(&fake, Permission::Screen));
        assert_eq!(
            *fake.calls.borrow(),
            ["register", "prompt", "register", "settings"]
        );
    }

    #[test]
    fn accessibility_does_not_touch_screen_capture() {
        let fake = Fake::default();
        assert!(!request_with(&fake, Permission::Control));
        assert_eq!(*fake.calls.borrow(), ["prompt"]);
    }

    #[test]
    fn granted_permission_asks_nothing() {
        let fake = Fake {
            granted: true,
            ..Default::default()
        };
        assert!(request_with(&fake, Permission::Screen));
        assert!(fake.calls.borrow().is_empty());
    }

    #[test]
    fn names_and_keys() {
        assert_eq!(Permission::from_name("screen"), Some(Permission::Screen));
        assert_eq!(Permission::from_name("control"), Some(Permission::Control));
        assert_eq!(Permission::from_name("camera"), None);
        assert_eq!(
            Permission::Screen.prompted_key(),
            "Remota.screenPermissionPrompted"
        );
        assert_eq!(
            Permission::Control.prompted_key(),
            "Remota.controlPermissionPrompted"
        );
    }
}
