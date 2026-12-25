//! Checks that other processes and files carry this program's own code signature.

use std::path::Path;
use std::ptr::NonNull;
use std::sync::LazyLock;

use objc2_core_foundation::{CFData, CFDictionary, CFRetained, CFString, CFType, CFURL};

type OsStatus = i32;
type CopiedRef = *mut Option<NonNull<CFType>>;

const SUCCESS: OsStatus = 0;
const DEFAULT_FLAGS: u32 = 0;

#[link(name = "Security", kind = "framework")]
unsafe extern "C-unwind" {
    static kSecGuestAttributeAudit: &'static CFString;

    fn SecCodeCopySelf(flags: u32, code: CopiedRef) -> OsStatus;
    fn SecCodeCopyStaticCode(code: &CFType, flags: u32, static_code: CopiedRef) -> OsStatus;
    fn SecCodeCopyDesignatedRequirement(
        static_code: &CFType,
        flags: u32,
        requirement: CopiedRef,
    ) -> OsStatus;
    fn SecCodeCopyGuestWithAttributes(
        host: Option<&CFType>,
        attributes: &CFDictionary,
        flags: u32,
        guest: CopiedRef,
    ) -> OsStatus;
    fn SecCodeCheckValidity(code: &CFType, flags: u32, requirement: &CFType) -> OsStatus;
    fn SecStaticCodeCreateWithPath(path: &CFURL, flags: u32, static_code: CopiedRef) -> OsStatus;
    fn SecStaticCodeCheckValidity(
        static_code: &CFType,
        flags: u32,
        requirement: &CFType,
    ) -> OsStatus;
}

/// `audit_token_t`. Its last word changes whenever the process runs another program.
pub type AuditToken = [u32; 8];
/// Index of the effective user id in an [`AuditToken`].
pub const UID: usize = 1;
/// Index of the process id in an [`AuditToken`].
pub const PID: usize = 5;

/// What a code signature must say.
pub struct Requirement(CFRetained<CFType>);

// SAFETY: a `SecRequirementRef` never changes after it was created.
unsafe impl Send for Requirement {}
// SAFETY: as above.
unsafe impl Sync for Requirement {}

/// This program's own designated requirement, read once. `None` when it is not signed.
pub fn own_requirement() -> Option<&'static Requirement> {
    static OWN: LazyLock<Option<Requirement>> = LazyLock::new(|| {
        // SAFETY: the out pointer is valid for the call.
        let code = copied(|out| unsafe { SecCodeCopySelf(DEFAULT_FLAGS, out) })?;
        // SAFETY: `code` is a `SecCodeRef`, and the out pointer is valid for the call.
        let on_disk = copied(|out| unsafe { SecCodeCopyStaticCode(&code, DEFAULT_FLAGS, out) })?;
        // SAFETY: `on_disk` is a `SecStaticCodeRef`, and the out pointer is valid for the call.
        copied(|out| unsafe { SecCodeCopyDesignatedRequirement(&on_disk, DEFAULT_FLAGS, out) })
            .map(Requirement)
    });
    OWN.as_ref()
}

/// Whether the running process that holds `token` meets `requirement`. An audit token, unlike a
/// process id, cannot be taken over by another process.
pub fn process_satisfies(token: &AuditToken, requirement: &Requirement) -> bool {
    let bytes: Vec<u8> = token.iter().flat_map(|word| word.to_ne_bytes()).collect();
    let token = CFData::from_bytes(&bytes);
    // SAFETY: a constant of the framework.
    let attributes = CFDictionary::from_slices(&[unsafe { kSecGuestAttributeAudit }], &[&*token]);
    // SAFETY: the dictionary maps the audit attribute to token data, as the function expects, and
    // the out pointer is valid for the call.
    let process = copied(|out| unsafe {
        SecCodeCopyGuestWithAttributes(None, attributes.as_opaque(), DEFAULT_FLAGS, out)
    });
    // SAFETY: both arguments are of the types the function expects.
    process.is_some_and(|process| unsafe {
        SecCodeCheckValidity(&process, DEFAULT_FLAGS, &requirement.0) == SUCCESS
    })
}

/// Whether the file at `path` is validly signed and meets `requirement`. Never without one.
pub fn file_satisfies(path: &Path, requirement: Option<&Requirement>) -> bool {
    let (Some(requirement), Some(url)) = (requirement, CFURL::from_file_path(path)) else {
        return false;
    };
    // SAFETY: the out pointer is valid for the call.
    copied(|out| unsafe { SecStaticCodeCreateWithPath(&url, DEFAULT_FLAGS, out) }).is_some_and(
        // SAFETY: both arguments are of the types the function expects.
        |code| unsafe {
            SecStaticCodeCheckValidity(&code, DEFAULT_FLAGS, &requirement.0) == SUCCESS
        },
    )
}

/// Runs a Security function that returns an owned object through its out pointer.
fn copied(create: impl FnOnce(CopiedRef) -> OsStatus) -> Option<CFRetained<CFType>> {
    let mut object = None;
    if create(&mut object) != SUCCESS {
        return None;
    }
    // SAFETY: Copy and Create functions return an owned reference.
    object.map(|object| unsafe { CFRetained::from_raw(object) })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::super::test_support::TempDir;
    use super::*;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C-unwind" {
        fn SecRequirementCreateWithString(
            text: &CFString,
            flags: u32,
            requirement: CopiedRef,
        ) -> OsStatus;
    }

    fn requirement(text: &str) -> Requirement {
        let text = CFString::from_str(text);
        // SAFETY: the out pointer is valid for the call.
        let object = copied(|out| unsafe { SecRequirementCreateWithString(&text, 0, out) });
        Requirement(object.expect("a valid requirement"))
    }

    #[test]
    fn replaced_file_is_checked_against_the_requirement_captured_before() {
        let dir = TempDir::new("signature");
        let signed_copy = |name: &str, identifier: &str| {
            let path = dir.path().join(name);
            fs::copy("/usr/bin/true", &path).unwrap();
            let status = Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-", "--identifier", identifier])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            path
        };
        let original = signed_copy("orig", "app.remota.host.test.refresh");
        let replacement = signed_copy("replacement", "app.remota.host.test.refresh");
        let other = signed_copy("wrong-id", "app.remota.host.test.other");
        let captured = requirement(r#"identifier "app.remota.host.test.refresh""#);
        fs::remove_file(original).unwrap();

        assert!(file_satisfies(&replacement, Some(&captured)));
        assert!(!file_satisfies(&other, Some(&captured)));
        assert!(!file_satisfies(&replacement, None));

        let unsigned = dir.path().join("unsigned");
        fs::write(&unsigned, "not a program").unwrap();
        assert!(!file_satisfies(&unsigned, Some(&captured)));
    }

    #[test]
    fn processes_are_checked_by_audit_token() {
        // No process has this token, so there is nothing to trust.
        assert!(!process_satisfies(&[0; 8], &requirement("always")));
    }
}
