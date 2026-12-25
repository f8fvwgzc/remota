//! Opens another host's viewer page: brings its window forward when it is already open,
//! otherwise opens a Chromium app window, otherwise the default browser.

use std::ptr::{self, NonNull};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplicationActivationOptions, NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration,
};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement};
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFString, CFType};
use objc2_foundation::{NSArray, NSBundle, NSFileHandle, NSString, NSTask, NSURL};

const SAFARI: &str = "com.apple.Safari";
const APP_MODE_BROWSERS: &[&str] = &[
    "com.google.Chrome",
    "com.google.Chrome.beta",
    "com.google.Chrome.dev",
    "com.google.Chrome.canary",
    "com.microsoft.edgemac",
    "com.microsoft.edgemac.Beta",
    "com.microsoft.edgemac.Dev",
    "com.microsoft.edgemac.Canary",
    "com.brave.Browser",
    "com.brave.Browser.beta",
    "com.brave.Browser.nightly",
    "org.chromium.Chromium",
    "net.imput.helium",
    "com.vivaldi.Vivaldi",
    "com.vivaldi.Vivaldi.snapshot",
];
const WINDOW_MENU_TITLES: &[&str] = &[
    "Window",
    "窗口",
    "視窗",
    "ウィンドウ",
    "윈도우",
    "Fenster",
    "Fenêtre",
    "Ventana",
    "Finestra",
    "Janela",
    "Окно",
    "Okno",
    "Venster",
    "Fönster",
    "Vindue",
    "Ikkuna",
    "Pencere",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    No,
    NewWindow,
    ExistingWindow,
}

/// Call on the main thread. `done` runs on the main thread too, possibly later.
pub fn open_viewer(url: &str, peer_name: &str, done: impl FnOnce(Opened) + Send + 'static) {
    let Some(page) = NSURL::URLWithString(&NSString::from_str(url)) else {
        return done(Opened::No);
    };
    let host = page.host().map(|h| h.to_string()).unwrap_or_default();
    if focus_existing_window(&title_prefixes(&[peer_name, &host])) {
        return done(Opened::ExistingWindow);
    }
    let Some((app_url, bundle_id)) = app_mode_browser(&page) else {
        return done(open_in_default_browser(&page));
    };
    let argument = format!("--app={url}");
    if is_running(&bundle_id) {
        // A running browser ignores launch arguments, but its executable forwards them.
        let started = executable(&app_url).is_some_and(|exe| spawn(&exe, &argument));
        return done(if started {
            Opened::NewWindow
        } else {
            open_in_default_browser(&page)
        });
    }
    let config = NSWorkspaceOpenConfiguration::configuration();
    config.setArguments(&NSArray::from_retained_slice(&[NSString::from_str(
        &argument,
    )]));
    config.setActivates(true);
    let pending = parking_lot::Mutex::new(Some((done, url.to_owned())));
    let finished = RcBlock::new(move |app: *mut NSRunningApplication, _| {
        let launched = !app.is_null();
        let Some((done, url)) = pending.lock().take() else {
            return;
        };
        DispatchQueue::main().exec_async(move || {
            let fallback = || {
                NSURL::URLWithString(&NSString::from_str(&url))
                    .map_or(Opened::No, |page| open_in_default_browser(&page))
            };
            done(if launched {
                Opened::NewWindow
            } else {
                fallback()
            });
        });
    });
    NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
        &app_url,
        &config,
        Some(&finished),
    );
}

fn open_in_default_browser(page: &NSURL) -> Opened {
    if NSWorkspace::sharedWorkspace().openURL(page) {
        Opened::NewWindow
    } else {
        Opened::No
    }
}

fn is_app_mode_browser(bundle_id: &str) -> bool {
    APP_MODE_BROWSERS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(bundle_id))
}

/// The default browser if it supports app windows, else the first installed one that does.
fn app_mode_browser(page: &NSURL) -> Option<(Retained<NSURL>, String)> {
    let workspace = NSWorkspace::sharedWorkspace();
    let recognised = |app: Retained<NSURL>| {
        let id = NSBundle::bundleWithURL(&app)?
            .bundleIdentifier()?
            .to_string();
        is_app_mode_browser(&id).then_some((app, id))
    };
    workspace
        .URLForApplicationToOpenURL(page)
        .and_then(recognised)
        .or_else(|| {
            APP_MODE_BROWSERS.iter().find_map(|id| {
                workspace
                    .URLForApplicationWithBundleIdentifier(&NSString::from_str(id))
                    .and_then(recognised)
            })
        })
}

fn is_running(bundle_id: &str) -> bool {
    !NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle_id))
        .is_empty()
}

fn executable(app_url: &NSURL) -> Option<Retained<NSURL>> {
    NSBundle::bundleWithURL(app_url)?.executableURL()
}

/// Uses NSTask because it keeps this process's sockets and files out of the browser.
fn spawn(executable: &NSURL, argument: &str) -> bool {
    let task = NSTask::new();
    task.setExecutableURL(Some(executable));
    task.setArguments(Some(&NSArray::from_retained_slice(&[NSString::from_str(
        argument,
    )])));
    let nowhere = NSFileHandle::fileHandleWithNullDevice();
    // SAFETY: a file handle is one of the two types these properties take.
    unsafe {
        task.setStandardInput(Some(&nowhere));
        task.setStandardOutput(Some(&nowhere));
        task.setStandardError(Some(&nowhere));
    }
    task.launchAndReturnError().is_ok()
}

/// Viewer windows are titled "<computer> · Remota".
fn title_prefixes(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .map(|name| format!("{} \u{b7}", name.to_lowercase()))
        .collect()
}

fn is_viewer_title(title: &str, prefixes: &[String]) -> bool {
    let title = title.trim().to_lowercase();
    title.contains(remota_core::brand::SERVICE_ID)
        && prefixes.iter().any(|prefix| title.starts_with(prefix))
}

fn focus_existing_window(prefixes: &[String]) -> bool {
    // SAFETY: takes no arguments and only reads this process's trust state.
    if prefixes.is_empty() || !unsafe { AXIsProcessTrusted() } {
        return false;
    }
    NSWorkspace::sharedWorkspace()
        .runningApplications()
        .iter()
        .any(|app| {
            let is_browser = app
                .bundleIdentifier()
                .map(|id| id.to_string())
                .is_some_and(|id| is_app_mode_browser(&id) || id == SAFARI);
            is_browser && focus_window_of(&app, prefixes)
        })
}

fn focus_window_of(app: &NSRunningApplication, prefixes: &[String]) -> bool {
    // SAFETY: creating an element for any process id is allowed; calls on it fail if it is gone.
    let root = Element(unsafe { AXUIElement::new_application(app.processIdentifier()) });
    let titled = |e: &Element| {
        e.string("AXTitle")
            .is_some_and(|t| is_viewer_title(&t, prefixes))
    };
    let found = match root.elements("AXWindows").into_iter().find(titled) {
        Some(window) => {
            window.unminimise();
            window.perform("AXRaise");
            true
        }
        // Windows in full-screen Spaces are only listed in the Window menu.
        None => root.window_menu_items().into_iter().any(|item| {
            titled(&item) && item.elements("AXChildren").is_empty() && item.perform("AXPress")
        }),
    };
    if found {
        #[expect(
            deprecated,
            reason = "no replacement brings another app forward on macOS 13"
        )]
        app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    }
    found
}

struct Element(CFRetained<AXUIElement>);

impl Element {
    fn attribute(&self, name: &str) -> Option<CFRetained<CFType>> {
        let mut value: *const CFType = ptr::null();
        // SAFETY: `value` is a valid out-pointer for the duration of the call.
        let status = unsafe {
            self.0
                .copy_attribute_value(&CFString::from_str(name), NonNull::from(&mut value))
        };
        let value = NonNull::new(value.cast_mut()).filter(|_| status == AXError::Success)?;
        // SAFETY: a successful copy returns a retained object that we now own.
        Some(unsafe { CFRetained::from_raw(value) })
    }

    fn string(&self, name: &str) -> Option<String> {
        Some(
            self.attribute(name)?
                .downcast::<CFString>()
                .ok()?
                .to_string(),
        )
    }

    fn element(&self, name: &str) -> Option<Element> {
        self.attribute(name)?
            .downcast::<AXUIElement>()
            .ok()
            .map(Element)
    }

    fn elements(&self, name: &str) -> Vec<Element> {
        let Some(array) = self
            .attribute(name)
            .and_then(|v| v.downcast::<CFArray>().ok())
        else {
            return Vec::new();
        };
        // SAFETY: attribute arrays hold only Core Foundation objects.
        let array = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(array) };
        array
            .iter()
            .filter_map(|v| v.downcast::<AXUIElement>().ok())
            .map(Element)
            .collect()
    }

    fn perform(&self, action: &str) -> bool {
        // SAFETY: the element and the action name are valid objects.
        unsafe { self.0.perform_action(&CFString::from_str(action)) == AXError::Success }
    }

    fn unminimise(&self) {
        let minimised = self
            .attribute("AXMinimized")
            .and_then(|v| v.downcast::<CFBoolean>().ok())
            .is_some_and(|v| v.as_bool());
        if minimised {
            let no = CFBoolean::new(false);
            // SAFETY: AXMinimized takes a CFBoolean.
            unsafe {
                self.0
                    .set_attribute_value(&CFString::from_static_str("AXMinimized"), no)
            };
        }
    }

    fn window_menu_items(&self) -> Vec<Element> {
        let Some(menu_bar) = self.element("AXMenuBar") else {
            return Vec::new();
        };
        let mut bar = menu_bar.elements("AXChildren");
        let named = bar.iter().position(|item| {
            item.string("AXTitle")
                .is_some_and(|t| WINDOW_MENU_TITLES.contains(&t.as_str()))
        });
        // In an unknown language it is still the last menu but one, before Help.
        let Some(index) = named.or_else(|| bar.len().checked_sub(2)) else {
            return Vec::new();
        };
        let window_menu = bar
            .swap_remove(index)
            .elements("AXChildren")
            .into_iter()
            .next();
        window_menu
            .map(|menu| menu.elements("AXChildren"))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_this_peers_viewer_windows() {
        let prefixes = title_prefixes(&["Studio Mac", " ", "studio.tail.ts.net"]);
        assert_eq!(prefixes.len(), 2);
        assert!(is_viewer_title("Studio Mac · Remota", &prefixes));
        assert!(is_viewer_title(
            "  studio.tail.ts.net · REMOTA - Chrome ",
            &prefixes
        ));
        assert!(!is_viewer_title("Studio Mac 2 · Remota", &prefixes));
        assert!(!is_viewer_title("Studio Mac · Notes", &prefixes));
        assert!(!is_viewer_title("Remota", &prefixes));
    }

    #[test]
    fn recognises_app_mode_browsers_in_any_case() {
        assert!(is_app_mode_browser("com.google.chrome"));
        assert!(is_app_mode_browser("com.microsoft.edgemac.Dev"));
        assert!(!is_app_mode_browser(SAFARI));
        assert!(!is_app_mode_browser("com.google.Chrome.app.abcdef"));
    }
}
