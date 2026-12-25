//! Code signature checks, so only a genuine Tailscale is run or trusted as a proxy.

use std::path::Path;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFURL, Type};
use objc2_security::{
    SecCSFlags, SecCode, SecRequirement, SecStaticCode, kSecCSSigningInformation,
    kSecCodeInfoTeamIdentifier, kSecGuestAttributePid,
};

const ERR_SEC_SUCCESS: i32 = 0;

pub(crate) const TAILSCALE_TEAM_ID: &str = "W5364U7YZB";

/// Developer ID builds carry the team in the leaf certificate; App Store builds are re-signed by
/// Apple, so they are recognised by the store marker and their bundle id instead.
const TAILSCALE_REQUIREMENT: &str = "anchor apple generic and \
     (certificate leaf[subject.OU] = \"W5364U7YZB\" or \
     (certificate leaf[field.1.2.840.113635.100.6.1.9] and \
     (identifier \"io.tailscale.ipn.macos.network-extension\" or identifier \"io.tailscale.ipn.macos\")))";

/// Calls a CoreFoundation "Copy"/"Create" function that returns through an out parameter.
fn created<T: Type>(call: impl FnOnce(NonNull<*mut T>) -> i32) -> Option<CFRetained<T>> {
    let mut out: *mut T = ptr::null_mut();
    if call(NonNull::from(&mut out)) != ERR_SEC_SUCCESS {
        return None;
    }
    // SAFETY: a successful Create/Copy call stores one object that the caller must release.
    NonNull::new(out).map(|object| unsafe { CFRetained::from_raw(object) })
}

fn requirement(text: &str) -> Option<CFRetained<SecRequirement>> {
    let text = CFString::from_str(text);
    // SAFETY: `out` points to a live local for the duration of the call.
    created(|out| unsafe { SecRequirement::create_with_string(&text, SecCSFlags::empty(), out) })
}

fn static_code(path: &Path) -> Option<CFRetained<SecStaticCode>> {
    let url = CFURL::from_file_path(path)?;
    // SAFETY: `out` points to a live local; the binding only differs in pointer constness.
    created(|out| unsafe { SecStaticCode::create_with_path(&url, SecCSFlags::empty(), out.cast()) })
}

fn team_id(code: &SecStaticCode) -> Option<String> {
    let flags = SecCSFlags::from_bits_retain(kSecCSSigningInformation);
    // SAFETY: `out` points to a live local; the binding only differs in pointer constness.
    let info = created::<CFDictionary>(|out| unsafe {
        SecCode::copy_signing_information(code, flags, out.cast())
    })?;
    // SAFETY: the signing information dictionary is keyed by CFString constants.
    let key = unsafe { kSecCodeInfoTeamIdentifier };
    // SAFETY: the key is a valid CFString; `value` returns a borrowed pointer or null.
    let value = NonNull::new(unsafe { info.value(ptr::from_ref(key).cast()) }.cast_mut())?;
    // SAFETY: every dictionary value is a CoreFoundation object, kept alive by `info`.
    let value = unsafe { value.cast::<objc2_core_foundation::CFType>().as_ref() };
    value.downcast_ref::<CFString>().map(ToString::to_string)
}

/// The executable belongs to an intact, Apple-anchored bundle signed by Tailscale's team.
pub(crate) fn is_tailscale_app(path: &Path) -> bool {
    let (Some(code), Some(rule)) = (static_code(path), requirement("anchor apple generic")) else {
        return false;
    };
    // SAFETY: both objects are valid for the duration of the call.
    let valid = unsafe { code.check_validity(SecCSFlags::empty(), Some(&rule)) } == ERR_SEC_SUCCESS;
    valid && team_id(&code).as_deref() == Some(TAILSCALE_TEAM_ID)
}

/// The running process is a genuine Tailscale build.
pub(crate) fn is_tailscale_process(pid: i32) -> bool {
    // SAFETY: a constant string exported by the Security framework.
    let key = unsafe { kSecGuestAttributePid };
    let attributes =
        CFDictionary::<CFString, CFNumber>::from_slices(&[key], &[&*CFNumber::new_i32(pid)]);
    // SAFETY: the dictionary maps the pid attribute to a CFNumber as documented, and `out` points
    // to a live local.
    let code = created(|out| unsafe {
        SecCode::copy_guest_with_attributes(
            None,
            Some(attributes.as_opaque()),
            SecCSFlags::empty(),
            out,
        )
    });
    let (Some(code), Some(rule)) = (code, requirement(TAILSCALE_REQUIREMENT)) else {
        return false;
    };
    // SAFETY: both objects are valid for the duration of the call.
    unsafe { code.check_validity(SecCSFlags::empty(), Some(&rule)) == ERR_SEC_SUCCESS }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches_tailscale_requirement(path: &str) -> bool {
        let code = static_code(Path::new(path)).unwrap();
        let rule = requirement(TAILSCALE_REQUIREMENT).unwrap();
        // SAFETY: both objects are valid for the duration of the call.
        unsafe { code.check_validity(SecCSFlags::empty(), Some(&rule)) == ERR_SEC_SUCCESS }
    }

    #[test]
    fn requirement_compiles_and_rejects_everything_but_tailscale() {
        assert!(requirement(TAILSCALE_REQUIREMENT).is_some());
        assert!(requirement("not a requirement (").is_none());
        assert!(!matches_tailscale_requirement("/usr/bin/curl"));
        assert!(!matches_tailscale_requirement("/Applications/Safari.app"));
        assert!(!is_tailscale_app(Path::new("/usr/bin/curl")));
        assert!(!is_tailscale_app(Path::new("/nonexistent")));
        if Path::new("/Applications/Tailscale.app").exists() {
            assert!(matches_tailscale_requirement("/Applications/Tailscale.app"));
        }
    }

    #[test]
    fn signature_details_are_readable() {
        // Apple's own tools satisfy the anchor but have no team, so only the team check refuses them.
        let code = static_code(Path::new("/usr/bin/curl")).unwrap();
        let anchor = requirement("anchor apple generic").unwrap();
        // SAFETY: both objects are valid for the duration of the call.
        let validity = unsafe { code.check_validity(SecCSFlags::empty(), Some(&anchor)) };
        assert_eq!(validity, ERR_SEC_SUCCESS);
        assert_eq!(team_id(&code), None);
    }

    #[test]
    fn this_process_is_not_tailscale() {
        assert!(!is_tailscale_process(std::process::id() as i32));
        assert!(!is_tailscale_process(-1));
    }
}
