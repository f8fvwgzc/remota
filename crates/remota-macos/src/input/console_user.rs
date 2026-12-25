//! Who is logged in at the screen of this Mac.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use dispatch2::DispatchQueue;
use libc::{gid_t, uid_t};
use objc2_core_foundation::{CFArray, CFIndex, CFRetained, CFString, CFType};

type Callback = unsafe extern "C-unwind" fn(
    store: NonNull<CFType>,
    changed_keys: *const CFArray,
    info: *mut c_void,
);

/// `SCDynamicStoreContext`
#[repr(C)]
struct Context {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<unsafe extern "C-unwind" fn(*const c_void) -> *const c_void>,
    release: Option<unsafe extern "C-unwind" fn(*const c_void)>,
    copy_description: Option<unsafe extern "C-unwind" fn(*const c_void) -> *const CFString>,
}

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C-unwind" {
    fn SCDynamicStoreCreate(
        allocator: *const CFType,
        name: &CFString,
        callback: Option<Callback>,
        context: *mut Context,
    ) -> Option<NonNull<CFType>>;
    fn SCDynamicStoreSetNotificationKeys(
        store: &CFType,
        keys: Option<&CFArray>,
        patterns: Option<&CFArray>,
    ) -> u8;
    fn SCDynamicStoreSetDispatchQueue(store: &CFType, queue: Option<&DispatchQueue>) -> u8;
    fn SCDynamicStoreCopyConsoleUser(
        store: Option<&CFType>,
        uid: *mut uid_t,
        gid: *mut gid_t,
    ) -> Option<NonNull<CFString>>;
}

const CONSOLE_USER_KEY: &str = "State:/Users/ConsoleUser";

/// A connection to the system configuration daemon. Reusing one is cheaper than asking without.
pub struct ConsoleUser(CFRetained<CFType>);

impl ConsoleUser {
    pub fn connect(name: &str) -> Option<Self> {
        let name = CFString::from_str(name);
        // SAFETY: no callback, so no context either.
        let store = unsafe { SCDynamicStoreCreate(ptr::null(), &name, None, ptr::null_mut()) }?;
        // SAFETY: a Create function returns an owned reference.
        Some(Self(unsafe { CFRetained::from_raw(store) }))
    }

    /// Calls `on_change` on `queue` whenever the console user changes, for the rest of the
    /// process. False when that cannot be set up.
    pub fn watch<F>(name: &str, queue: &DispatchQueue, on_change: F) -> bool
    where
        F: Fn(&ConsoleUser) + Send + Sync + 'static,
    {
        unsafe extern "C-unwind" fn changed<F: Fn(&ConsoleUser)>(
            store: NonNull<CFType>,
            _: *const CFArray,
            info: *mut c_void,
        ) {
            // SAFETY: `info` is the `F` leaked below.
            let on_change = unsafe { &*info.cast::<F>() };
            // SAFETY: the store is alive for the call, so it can be retained.
            on_change(&ConsoleUser(unsafe { CFRetained::retain(store) }));
        }

        let mut context = Context {
            version: 0,
            info: Box::into_raw(Box::new(on_change)).cast(),
            retain: None,
            release: None,
            copy_description: None,
        };
        let callback: Callback = changed::<F>;
        let name = CFString::from_str(name);
        // SAFETY: the context is copied during the call.
        let store =
            unsafe { SCDynamicStoreCreate(ptr::null(), &name, Some(callback), &mut context) };
        let Some(store) = store else {
            return false;
        };
        // SAFETY: a Create function returns an owned reference.
        let store = unsafe { CFRetained::from_raw(store) };
        let keys = CFArray::from_retained_objects(&[CFString::from_str(CONSOLE_USER_KEY)]);
        // SAFETY: the arguments are of the types the functions expect.
        let watching = unsafe {
            SCDynamicStoreSetNotificationKeys(&store, Some(keys.as_opaque()), None) != 0
                && SCDynamicStoreSetDispatchQueue(&store, Some(queue)) != 0
        };
        if watching {
            // Releasing the store would end the watch.
            std::mem::forget(store);
        }
        watching
    }
}

/// Whether `peer` is root or the user at the screen right now.
pub fn is_authorized(peer: uid_t, console: Option<&ConsoleUser>) -> bool {
    peer == 0 || authorizes(peer, logged_in(console))
}

/// Root always may; anyone else only while they are the console user.
fn authorizes(peer: uid_t, console: Option<uid_t>) -> bool {
    peer == 0 || console == Some(peer)
}

/// `None` at the login window.
fn logged_in(console: Option<&ConsoleUser>) -> Option<uid_t> {
    let mut uid = 0;
    let store = console.map(|console| &*console.0);
    // SAFETY: `uid` is valid for the call, and the group is not asked for.
    let name = unsafe { SCDynamicStoreCopyConsoleUser(store, &mut uid, ptr::null_mut()) }?;
    // SAFETY: a Copy function returns an owned reference.
    let name = unsafe { CFRetained::from_raw(name) }.to_string();
    (!name.is_empty() && name != "loginwindow").then_some(uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_root_and_the_console_user_are_authorized() {
        assert!(authorizes(501, Some(501)));
        assert!(!authorizes(502, Some(501)));
        assert!(authorizes(0, Some(501)));
        assert!(authorizes(0, None));
        assert!(!authorizes(501, None));
        assert!(!authorizes(501, Some(0)));
    }

    #[test]
    fn a_store_gives_the_same_answer_as_none() {
        let console = ConsoleUser::connect("app.remota.host.test").expect("a store");
        assert_eq!(logged_in(Some(&console)), logged_in(None));
        assert!(is_authorized(0, None));
        assert!(!is_authorized(uid_t::MAX - 1, Some(&console)));
    }
}
