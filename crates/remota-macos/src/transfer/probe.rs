//! Finds out what a file dropped at a point would land on: a folder, the desktop or an app.

use std::ffi::c_float;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::ptr::{self, NonNull};
use std::thread;
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_app_kit::NSRunningApplication;
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement};
use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType, CFURL, CGPoint, CGRect};
use objc2_core_graphics::{
    CGDisplayBounds, CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo,
    CGWindowListOption, kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer,
    kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL, NSURLIsPackageKey};
use parking_lot::Mutex;
use remota_core::traits::{DropPoint, DropTarget};

use super::paths;
use super::strings::{ns_string, rust_string};

const PASTE_SHORTCUT: &str = "⌘V";
const FINDER: &str = "Finder";
const FINDER_BUNDLE_ID: &str = "com.apple.finder";
/// Parts of the system that cover the screen but take no files.
const IGNORED_OWNERS: [&str; 6] = [
    "Window Server",
    "Dock",
    "Control Center",
    "Notification Center",
    "SystemUIServer",
    "Spotlight",
];
const IGNORED_BUNDLE_IDS: [&str; 5] = [
    "com.apple.dock",
    "com.apple.controlcenter",
    "com.apple.notificationcenterui",
    "com.apple.systemuiserver",
    "com.apple.Spotlight",
];
/// An app that does not answer must not hold up the probe.
const AX_TIMEOUT_SECONDS: c_float = 0.15;
const FINDER_CACHE_TTL: Duration = Duration::from_millis(2500);
const FINDER_CACHE_SIZE: usize = 64;
const FINDER_SCRIPT_TIMEOUT: Duration = Duration::from_millis(600);
/// Prints the folder shown in the Finder window with the given id, or else the given bounds.
const FINDER_SCRIPT: &str = r#"on run argv
if (count of argv) < 5 then return ""
set targetID to (item 1 of argv) as integer
set tLeft to (item 2 of argv) as integer
set tTop to (item 3 of argv) as integer
set tRight to (item 4 of argv) as integer
set tBottom to (item 5 of argv) as integer
tell application "Finder"
if (count of Finder windows) is 0 then return ""
repeat with w in Finder windows
try
if (id of w) is targetID then return POSIX path of (target of w as alias)
end try
end repeat
repeat with w in Finder windows
try
set b to bounds of w
if ((item 1 of b) - tLeft) >= -2 and ((item 1 of b) - tLeft) <= 2 and ((item 2 of b) - tTop) >= -2 and ((item 2 of b) - tTop) <= 2 and ((item 3 of b) - tRight) >= -2 and ((item 3 of b) - tRight) <= 2 and ((item 4 of b) - tBottom) >= -2 and ((item 4 of b) - tBottom) <= 2 then return POSIX path of (target of w as alias)
end try
end repeat
end tell
return ""
end run"#;

fn target(kind: &str, label: &str, path: Option<String>) -> DropTarget {
    DropTarget {
        kind: kind.into(),
        label: label.into(),
        path,
        paste_shortcut: PASTE_SHORTCUT.into(),
    }
}

fn folder(path: String) -> DropTarget {
    let name = Path::new(&path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    target("folder", &name.unwrap_or_else(|| "/".into()), Some(path))
}

fn desktop() -> DropTarget {
    target("desktop", "Desktop", None)
}

/// Where files go when there is no better place for them.
fn downloads() -> DropTarget {
    target("downloads", "Downloads", None)
}

// ---------------------------------------------------------------------------------------------
// Geometry and folders

/// The point in global coordinates, which start at the top left of the main display.
pub fn screen_point(point: DropPoint) -> CGPoint {
    point_in(CGDisplayBounds(point.display), point.x, point.y)
}

fn point_in(bounds: CGRect, x: f64, y: f64) -> CGPoint {
    if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
        return CGPoint::ZERO;
    }
    CGPoint {
        x: bounds.origin.x + x.clamp(0.0, 1.0) * bounds.size.width,
        y: bounds.origin.y + y.clamp(0.0, 1.0) * bounds.size.height,
    }
}

fn contains(rect: CGRect, point: CGPoint) -> bool {
    (rect.origin.x..rect.origin.x + rect.size.width).contains(&point.x)
        && (rect.origin.y..rect.origin.y + rect.size.height).contains(&point.y)
}

/// The folder a `file://` URL points to, if files can be written there.
fn folder_from_url_text(text: &str, reject_packages: bool) -> Option<String> {
    let text = paths::trim(text);
    if text.is_empty() {
        return None;
    }
    folder_from_url(&*NSURL::URLWithString(&ns_string(text))?, reject_packages)
}

fn folder_from_url(url: &NSURL, reject_packages: bool) -> Option<String> {
    let host = url
        .host()
        .map(|host| rust_string(&host))
        .unwrap_or_default();
    if !url.isFileURL() || !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    writable_folder(&rust_string(&*url.path()?), reject_packages)
}

fn writable_folder(path: &str, reject_packages: bool) -> Option<String> {
    if !path.starts_with('/') {
        return None;
    }
    let canonical = paths::canonical(path)?;
    let dir = Path::new(&canonical);
    let usable =
        dir.is_dir() && paths::is_writable(dir) && !(reject_packages && is_package(&canonical));
    usable.then_some(canonical)
}

/// Apps and other folders that Finder shows as a single file.
fn is_package(path: &str) -> bool {
    let Some(url) = paths::file_url(path) else {
        return false;
    };
    let mut value: Option<Retained<AnyObject>> = None;
    // SAFETY: a constant key Foundation defines, whose value is a boolean number.
    let read = unsafe { url.getResourceValue_forKey_error(&mut value, NSURLIsPackageKey) };
    read.is_ok()
        && value
            .and_then(|value| value.downcast::<NSNumber>().ok())
            .is_some_and(|value| value.as_bool())
}

// ---------------------------------------------------------------------------------------------
// Windows

#[derive(Debug, Clone, PartialEq)]
struct Window {
    number: i64,
    pid: libc::pid_t,
    owner: String,
    layer: i64,
    alpha: f64,
    bounds: CGRect,
}

impl Window {
    fn read(info: &NSDictionary<NSString, AnyObject>) -> Option<Self> {
        let get = |key: &CFString| info.objectForKey(key.as_ref());
        let number = |key| get(key)?.downcast::<NSNumber>().ok();
        // SAFETY: constant strings Core Graphics defines.
        let (id, pid, name, layer, alpha, bounds) = unsafe {
            (
                kCGWindowNumber,
                kCGWindowOwnerPID,
                kCGWindowOwnerName,
                kCGWindowLayer,
                kCGWindowAlpha,
                kCGWindowBounds,
            )
        };
        let bounds = get(bounds)?.downcast::<NSDictionary>().ok()?;
        let bounds: *const NSDictionary = &*bounds;
        let mut rect = CGRect::ZERO;
        // SAFETY: `NSDictionary` is toll-free bridged to `CFDictionary`, the function checks the
        // values in it, and `rect` is a valid place to write to.
        if !unsafe {
            CGRectMakeWithDictionaryRepresentation(
                bounds.cast::<CFDictionary>().as_ref(),
                &mut rect,
            )
        } {
            return None;
        }
        let owner = get(name)
            .and_then(|name| name.downcast::<NSString>().ok())
            .map(|name| rust_string(&name));
        Some(Self {
            number: number(id).map_or(0, |n| n.longLongValue()),
            pid: number(pid)?.intValue(),
            owner: paths::trim(&owner.unwrap_or_default()).to_owned(),
            layer: number(layer)?.longLongValue(),
            alpha: number(alpha).map_or(1.0, |n| n.doubleValue()),
            bounds: rect,
        })
    }
}

/// Every window on screen, front to back. `None` when the system does not say.
fn windows_on_screen() -> Option<Vec<Window>> {
    autoreleasepool(|_| {
        let options =
            CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
        let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID)?;
        // SAFETY: `CFArray` is toll-free bridged to `NSArray`, and this one is documented to hold
        // dictionaries with string keys.
        let list =
            unsafe { &*ptr::from_ref(&*list).cast::<NSArray<NSDictionary<NSString, AnyObject>>>() };
        Some(list.iter().filter_map(|info| Window::read(&info)).collect())
    })
}

fn own_pid() -> libc::pid_t {
    std::process::id().cast_signed()
}

/// The frontmost ordinary window under the point that is not ours.
fn window_at(windows: &[Window], point: CGPoint, own_pid: libc::pid_t) -> Option<&Window> {
    windows.iter().find(|window| {
        window.pid != own_pid
            && window.layer == 0
            && window.alpha > 0.01
            && window.bounds.size.width >= 2.0
            && window.bounds.size.height >= 2.0
            && contains(window.bounds, point)
            && !window.owner.is_empty()
            && !IGNORED_OWNERS.contains(&window.owner.as_str())
    })
}

fn finder_window_at(windows: &[Window], point: CGPoint, own_pid: libc::pid_t) -> Option<&Window> {
    window_at(windows, point, own_pid).filter(|window| window.owner == FINDER)
}

// ---------------------------------------------------------------------------------------------
// Accessibility

/// The parts of an accessibility element the probe reads.
trait Element: Clone {
    fn text(&self, attribute: &str) -> Option<String>;
    fn folder(&self, attribute: &str, reject_packages: bool) -> Option<String>;
    fn element(&self, attribute: &str) -> Option<Self>;

    fn is_window(&self) -> bool {
        self.text("AXRole").as_deref() == Some("AXWindow")
    }

    fn is_window_or_app(&self) -> bool {
        matches!(
            self.text("AXRole").as_deref(),
            Some("AXWindow" | "AXApplication")
        )
    }

    fn parent(&self) -> Option<Self> {
        self.element("AXParent")
    }
}

#[derive(Clone)]
struct AxElement(CFRetained<AXUIElement>);

impl AxElement {
    fn new(element: CFRetained<AXUIElement>) -> Self {
        // SAFETY: a valid element; failing only leaves the default timeout in place.
        unsafe { element.set_messaging_timeout(AX_TIMEOUT_SECONDS) };
        Self(element)
    }

    fn at(point: CGPoint) -> Option<Self> {
        // SAFETY: creating the system-wide element has no preconditions.
        let system = Self::new(unsafe { AXUIElement::new_system_wide() });
        let mut hit: *const AXUIElement = ptr::null();
        // SAFETY: `hit` is a valid place for the result, which we own on success.
        let found = unsafe {
            let out = NonNull::from(&mut hit);
            let error =
                system
                    .0
                    .copy_element_at_position(point.x as c_float, point.y as c_float, out);
            owned(error, hit)
        };
        found.map(Self::new)
    }

    fn pid(&self) -> Option<libc::pid_t> {
        let mut pid = 0;
        // SAFETY: `pid` is a valid place for the result.
        let error = unsafe { self.0.pid(NonNull::from(&mut pid)) };
        (error == AXError::Success && pid > 0).then_some(pid)
    }

    fn attribute(&self, name: &str) -> Option<CFRetained<CFType>> {
        let mut value: *const CFType = ptr::null();
        // SAFETY: `value` is a valid place for the result, which we own on success.
        unsafe {
            let error = self
                .0
                .copy_attribute_value(&CFString::from_str(name), NonNull::from(&mut value));
            owned(error, value)
        }
    }
}

/// # Safety
/// On success, `value` must be null or a reference the caller owns.
unsafe fn owned<T: objc2_core_foundation::Type>(
    error: AXError,
    value: *const T,
) -> Option<CFRetained<T>> {
    let value = NonNull::new(value.cast_mut()).filter(|_| error == AXError::Success)?;
    // SAFETY: guaranteed by the caller.
    Some(unsafe { CFRetained::from_raw(value) })
}

impl Element for AxElement {
    fn text(&self, attribute: &str) -> Option<String> {
        self.attribute(attribute)?
            .downcast_ref::<CFString>()
            .map(|text| text.to_string())
    }

    fn folder(&self, attribute: &str, reject_packages: bool) -> Option<String> {
        folder_from_attribute(&*self.attribute(attribute)?, reject_packages)
    }

    fn element(&self, attribute: &str) -> Option<Self> {
        self.attribute(attribute)?
            .downcast::<AXUIElement>()
            .ok()
            .map(Self::new)
    }
}

/// Apps give locations either as a URL or as its text.
fn folder_from_attribute(value: &CFType, reject_packages: bool) -> Option<String> {
    if let Some(url) = value.downcast_ref::<CFURL>() {
        return folder_from_url(url.as_ref(), reject_packages);
    }
    folder_from_url_text(
        &value.downcast_ref::<CFString>()?.to_string(),
        reject_packages,
    )
}

struct App {
    name: String,
    bundle_id: String,
}

impl App {
    fn with_pid(pid: libc::pid_t) -> Self {
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid);
        let name = app
            .as_ref()
            .and_then(|app| app.localizedName())
            .map(|name| rust_string(&name));
        let bundle_id = app
            .as_ref()
            .and_then(|app| app.bundleIdentifier())
            .map(|id| rust_string(&id));
        Self {
            name: paths::trim(&name.unwrap_or_default()).to_owned(),
            bundle_id: bundle_id.unwrap_or_default(),
        }
    }

    fn is_ignored(&self) -> bool {
        IGNORED_OWNERS.contains(&self.name.as_str())
            || IGNORED_BUNDLE_IDS.contains(&self.bundle_id.as_str())
    }

    fn is_finder(&self) -> bool {
        self.bundle_id == FINDER_BUNDLE_ID || self.name == FINDER
    }

    fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.bundle_id
        } else {
            &self.name
        }
    }
}

/// What accessibility says about a point.
#[derive(Debug, PartialEq)]
enum Answer {
    Target(DropTarget),
    /// A Finder window that does not say which folder it shows.
    AskFinder(Window),
    /// Nothing useful; go by the window list instead.
    Unknown,
}

fn ask_accessibility(point: CGPoint) -> Answer {
    let Some(element) = AxElement::at(point) else {
        return Answer::Unknown;
    };
    let Some(pid) = element.pid().filter(|pid| *pid != own_pid()) else {
        return Answer::Unknown;
    };
    let app = App::with_pid(pid);
    if app.is_ignored() {
        return Answer::Unknown;
    }
    if app.is_finder() {
        let finder_window = || {
            finder_window_at(&windows_on_screen().unwrap_or_default(), point, own_pid()).cloned()
        };
        return ask_finder_element(&element, finder_window);
    }
    match app.label() {
        "" => Answer::Unknown,
        label => Answer::Target(target("app", label, None)),
    }
}

fn ask_finder_element<E: Element>(
    element: &E,
    finder_window: impl FnOnce() -> Option<Window>,
) -> Answer {
    if let Some(path) = hovered_folder(element) {
        return Answer::Target(folder(path));
    }
    let window = enclosing_window(element);
    if let Some(path) = window
        .as_ref()
        .and_then(|window| window.folder("AXDocument", false))
    {
        return Answer::Target(folder(path));
    }
    match finder_window() {
        Some(finder) if window.is_some() => Answer::AskFinder(finder),
        None if is_desktop(element, window.as_ref()) => Answer::Target(desktop()),
        _ => Answer::Unknown,
    }
}

/// Reads the element and its parents, `count` in all, but nothing from the window upwards.
fn climb<E: Element, R>(element: &E, count: u32, read: &impl Fn(&E) -> Option<R>) -> Option<R> {
    if count == 0 || element.is_window_or_app() {
        return None;
    }
    read(element).or_else(|| climb(&element.parent()?, count - 1, read))
}

/// The folder whose icon or row is under the point.
fn hovered_folder<E: Element>(element: &E) -> Option<String> {
    climb(element, 3, &|element| element.folder("AXURL", true))
}

fn enclosing_window<E: Element>(element: &E) -> Option<E> {
    if element.is_window() {
        return Some(element.clone());
    }
    element.element("AXWindow").or_else(|| {
        std::iter::successors(element.parent(), E::parent)
            .take(16)
            .find(E::is_window)
    })
}

fn is_desktop<E: Element>(element: &E, window: Option<&E>) -> bool {
    let is_desktop_area = |element: &E| {
        element.text("AXRole").as_deref() == Some("AXScrollArea")
            && element
                .text("AXDescription")
                .is_some_and(|text| text.to_lowercase() == "desktop")
    };
    window.is_some_and(|window| window.text("AXSubrole").as_deref() == Some("AXDesktop"))
        || climb(element, 6, &|element| {
            is_desktop_area(element).then_some(())
        })
        .is_some()
}

// ---------------------------------------------------------------------------------------------
// The probe

struct CachedFolder {
    window: i64,
    path: Option<String>,
    expires_at: Instant,
}

#[derive(Default)]
pub struct DropProbe {
    /// Asking Finder takes a while, and the viewer probes repeatedly during a drag.
    finder_cache: Mutex<Vec<CachedFolder>>,
}

impl DropProbe {
    pub fn probe(&self, point: DropPoint) -> DropTarget {
        autoreleasepool(|_| {
            let point = screen_point(point);
            // SAFETY: only reads whether permission was given; it never asks for it.
            let answer = if unsafe { AXIsProcessTrusted() } {
                ask_accessibility(point)
            } else {
                Answer::Unknown
            };
            match answer {
                Answer::Target(target) => target,
                Answer::AskFinder(window) => self.finder_target(&window, ask_finder),
                Answer::Unknown => {
                    self.window_target(windows_on_screen().as_deref(), point, own_pid(), ask_finder)
                }
            }
        })
    }

    fn window_target(
        &self,
        windows: Option<&[Window]>,
        point: CGPoint,
        own_pid: libc::pid_t,
        ask: impl FnOnce(&Window) -> Option<String>,
    ) -> DropTarget {
        let Some(windows) = windows else {
            return downloads();
        };
        match window_at(windows, point, own_pid) {
            Some(window) if window.owner == FINDER => self.finder_target(window, ask),
            Some(window) => target("app", &window.owner, None),
            None => desktop(),
        }
    }

    fn finder_target(
        &self,
        window: &Window,
        ask: impl FnOnce(&Window) -> Option<String>,
    ) -> DropTarget {
        let shown = if window.number == 0 {
            None
        } else {
            self.finder_folder(window, ask)
        };
        shown
            .and_then(|path| writable_folder(&path, false))
            .map_or_else(downloads, folder)
    }

    fn finder_folder(
        &self,
        window: &Window,
        ask: impl FnOnce(&Window) -> Option<String>,
    ) -> Option<String> {
        let now = Instant::now();
        let hit = |entry: &&CachedFolder| entry.window == window.number && entry.expires_at > now;
        if let Some(entry) = self.finder_cache.lock().iter().find(hit) {
            return entry.path.clone();
        }
        let path = ask(window);
        let expires_at = Instant::now() + FINDER_CACHE_TTL;
        let mut cache = self.finder_cache.lock();
        cache.retain(|entry| entry.window != window.number && entry.expires_at > now);
        if cache.len() >= FINDER_CACHE_SIZE {
            cache.remove(0);
        }
        cache.push(CachedFolder {
            window: window.number,
            path: path.clone(),
            expires_at,
        });
        path
    }
}

fn ask_finder(window: &Window) -> Option<String> {
    let (origin, size) = (window.bounds.origin, window.bounds.size);
    let edges = [
        origin.x,
        origin.y,
        origin.x + size.width,
        origin.y + size.height,
    ];
    let mut child = Command::new("/usr/bin/osascript")
        .args(["-e", FINDER_SCRIPT, "--", &window.number.to_string()])
        .args(edges.map(|edge| (edge.round() as i64).to_string()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + FINDER_SCRIPT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let mut output = String::new();
    child
        .stdout
        .take()?
        .read_to_string(&mut output)
        .ok()
        .filter(|_| status.success())?;
    let path = paths::trim(&output);
    let path = path
        .strip_suffix('/')
        .filter(|path| !path.is_empty())
        .unwrap_or(path);
    (!path.is_empty()).then(|| path.to_owned())
}

/// The app that would receive a click at the point.
pub fn app_at(point: CGPoint) -> Option<libc::pid_t> {
    autoreleasepool(|_| {
        // SAFETY: only reads whether permission was given; it never asks for it.
        let element = if unsafe { AXIsProcessTrusted() } {
            AxElement::at(point)
        } else {
            None
        };
        let pid = element.and_then(|element| element.pid());
        let pid = pid.filter(|pid| *pid != own_pid() && !App::with_pid(*pid).is_ignored());
        pid.or_else(|| {
            let mut windows = windows_on_screen()?;
            windows.retain(|window| window.pid > 0);
            window_at(&windows, point, own_pid()).map(|window| window.pid)
        })
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::rc::Rc;

    use objc2_core_foundation::{CFNumber, CGSize};

    use super::super::paths::testing::TempDir;
    use super::*;

    const ME: libc::pid_t = 1;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect {
            origin: CGPoint { x, y },
            size: CGSize { width, height },
        }
    }

    fn at(x: f64, y: f64) -> CGPoint {
        CGPoint { x, y }
    }

    fn window(number: i64, owner: &str, bounds: CGRect) -> Window {
        Window {
            number,
            pid: 100 + number as i32,
            owner: owner.into(),
            layer: 0,
            alpha: 1.0,
            bounds,
        }
    }

    fn url_of(path: &Path) -> String {
        let url = paths::file_url(path.to_str().unwrap()).unwrap();
        url.absoluteString().unwrap().to_string()
    }

    #[test]
    fn points_are_clamped_to_the_display() {
        let bounds = rect(-1000.0, 200.0, 1000.0, 500.0);
        assert_eq!(point_in(bounds, 0.25, 0.5), at(-750.0, 450.0));
        assert_eq!(point_in(bounds, -3.0, 7.0), at(-1000.0, 700.0));
        assert_eq!(point_in(CGRect::ZERO, 0.5, 0.5), CGPoint::ZERO);
    }

    #[test]
    fn folder_urls() {
        let tmp = TempDir::new();
        let cjk = tmp.dir("Drop Test 测试目录 日本語");
        let canonical = cjk.to_str();
        let read = |url: &str| folder_from_url_text(url, false);

        let with_slash = url_of(&cjk);
        assert!(with_slash.starts_with("file:///") && with_slash.ends_with('/'));
        let url = with_slash.trim_end_matches('/');
        assert_eq!(read(&with_slash).as_deref(), canonical);
        assert_eq!(read(url).as_deref(), canonical);
        assert_eq!(read(&format!("  {url}\n")).as_deref(), canonical);
        for local in ["file://localhost/", "file://LOCALHOST/"] {
            assert_eq!(read(&url.replace("file:///", local)).as_deref(), canonical);
        }
        assert_eq!(
            read(&url.replace("file:///", "file://evil.example.com/")),
            None
        );
        for bad in [
            "",
            "   \n  ",
            "https://example.com/folder",
            "http://localhost/tmp",
            "smb://server/share",
            "afp://server/share",
            "javascript:alert(1)",
            cjk.to_str().unwrap(),
        ] {
            assert_eq!(read(bad), None, "{bad}");
        }

        assert_eq!(read(&url_of(&tmp.file("readme.txt", "hi"))), None);
        assert_eq!(read(&url_of(&tmp.join("MissingDir"))), None);
        let read_only = tmp.dir("ReadOnly");
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o555)).unwrap();
        assert_eq!(read(&url_of(&read_only)), None);
        let app = url_of(&tmp.dir("Fake.app"));
        assert_eq!(folder_from_url_text(&app, true), None);
        assert!(folder_from_url_text(&app, false).is_some());
    }

    #[test]
    fn folder_attributes_are_urls_or_their_text() {
        let tmp = TempDir::new();
        let ns_url = paths::file_url(tmp.to_str().unwrap()).unwrap();
        let url: &CFURL = ns_url.as_ref();
        assert_eq!(folder_from_attribute(url, false).as_deref(), tmp.to_str());
        let text = CFString::from_str(&url_of(&tmp));
        assert_eq!(folder_from_attribute(&text, false).as_deref(), tmp.to_str());
        assert_eq!(folder_from_attribute(&CFNumber::new_i32(42), false), None);
    }

    #[test]
    fn the_frontmost_ordinary_window_is_hit() {
        let all = rect(0.0, 0.0, 100.0, 100.0);
        let mut mine = window(1, "Remota", all);
        mine.pid = ME;
        let mut menu = window(2, "Menu", all);
        menu.layer = 25;
        let mut faint = window(3, "Faint", all);
        faint.alpha = 0.01;
        let windows = [
            mine,
            menu,
            faint,
            window(4, "Thin", rect(0.0, 0.0, 1.0, 100.0)),
            window(5, "Dock", all),
            window(6, "", all),
            window(7, "Elsewhere", rect(50.0, 0.0, 50.0, 100.0)),
            window(8, "Notes", rect(0.0, 0.0, 50.0, 100.0)),
            window(9, "Finder", all),
        ];
        let hit = |x, y| window_at(&windows, at(x, y), ME).map(|window| window.number);
        assert_eq!(
            [
                hit(0.0, 0.0),
                hit(49.9, 99.9),
                hit(50.0, 1.0),
                hit(100.0, 1.0)
            ],
            [Some(8), Some(8), Some(7), None]
        );
        // Another app's window in front hides Finder's.
        assert_eq!(finder_window_at(&windows, at(1.0, 1.0), ME), None);
        assert_eq!(
            finder_window_at(&windows[8..], at(1.0, 1.0), ME).map(|w| w.number),
            Some(9)
        );
    }

    #[test]
    fn window_descriptions_are_read() {
        let bounds = {
            let edges = [("X", 1.0), ("Y", 2.0), ("Width", 30.0), ("Height", 40.0)];
            let keys = edges.map(|(key, _)| NSString::from_str(key));
            let values = edges.map(|(_, value)| NSNumber::new_f64(value));
            NSDictionary::from_slices(
                &keys.each_ref().map(|k| &**k),
                &values.each_ref().map(|v| &**v),
            )
        };
        let row = |with_bounds: bool| {
            let mut entries: Vec<(&str, Retained<AnyObject>)> = vec![
                ("kCGWindowNumber", NSNumber::new_i64(77).into()),
                ("kCGWindowOwnerPID", NSNumber::new_i32(500).into()),
                ("kCGWindowOwnerName", NSString::from_str(" Finder ").into()),
                ("kCGWindowLayer", NSNumber::new_i32(0).into()),
            ];
            if with_bounds {
                entries.push(("kCGWindowBounds", bounds.clone().into()));
            }
            let keys: Vec<_> = entries
                .iter()
                .map(|(key, _)| NSString::from_str(key))
                .collect();
            let keys: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
            let values: Vec<&AnyObject> = entries.iter().map(|(_, value)| &**value).collect();
            Window::read(&NSDictionary::from_slices(&keys, &values))
        };
        let expected = Window {
            pid: 500,
            ..window(77, "Finder", rect(1.0, 2.0, 30.0, 40.0))
        };
        assert_eq!(row(true), Some(expected));
        assert_eq!(row(false), None);
    }

    #[test]
    fn the_real_window_list_is_readable() {
        // There is none without a graphical session.
        for window in windows_on_screen().unwrap_or_default() {
            assert!(
                window.pid > 0 && window.bounds.size.width >= 0.0,
                "{window:?}"
            );
        }
    }

    #[test]
    fn without_accessibility_the_window_list_decides() {
        let tmp = TempDir::new();
        let probe = DropProbe::default();
        let windows = [
            window(1, "Notes", rect(0.0, 0.0, 10.0, 10.0)),
            window(2, "Finder", rect(20.0, 0.0, 10.0, 10.0)),
            window(3, "Finder", rect(40.0, 0.0, 10.0, 10.0)),
            window(0, "Finder", rect(60.0, 0.0, 10.0, 10.0)),
        ];
        let ask = |window: &Window| match window.number {
            0 => panic!("a window without a number cannot be asked about"),
            2 => tmp.to_str().map(str::to_owned),
            _ => None,
        };
        let hit = |x| probe.window_target(Some(&windows), at(x, 5.0), ME, ask);
        assert_eq!(hit(5.0), target("app", "Notes", None));
        assert_eq!(hit(25.0), folder(tmp.to_str().unwrap().into()));
        assert_eq!(hit(45.0), downloads());
        assert_eq!(hit(65.0), downloads());
        assert_eq!(hit(95.0), desktop());
        assert_eq!(
            probe.window_target(None, at(0.0, 0.0), ME, ask),
            downloads()
        );
    }

    #[test]
    fn finder_is_not_asked_again_right_away() {
        let probe = DropProbe::default();
        let asked = Cell::new(0);
        let ask = |_: &Window| {
            asked.set(asked.get() + 1);
            None
        };
        for number in [1, 1, 2, 1] {
            probe.finder_folder(&window(number, "Finder", CGRect::ZERO), ask);
        }
        assert_eq!(asked.get(), 2);
        probe
            .finder_cache
            .lock()
            .iter_mut()
            .for_each(|entry| entry.expires_at = Instant::now());
        probe.finder_folder(&window(1, "Finder", CGRect::ZERO), ask);
        assert_eq!((asked.get(), probe.finder_cache.lock().len()), (3, 1));
        for number in 0..200 {
            probe.finder_folder(&window(number, "Finder", CGRect::ZERO), ask);
        }
        assert_eq!(probe.finder_cache.lock().len(), FINDER_CACHE_SIZE);
    }

    #[test]
    fn labels_and_payload() {
        let target = folder("/Users/me/My Files".into());
        assert_eq!(target.label, "My Files");
        assert_eq!(folder("/".into()).label, "/");
        let value = target.to_value();
        assert_eq!(
            (&value["kind"], &value["pasteShortcut"]),
            (&"folder".into(), &"⌘V".into())
        );
        assert_eq!(value["path"], "/Users/me/My Files");
        assert!(desktop().to_value().get("path").is_none());
    }

    #[derive(Clone, Default)]
    struct FakeElement(Rc<FakeParts>);

    #[derive(Default)]
    struct FakeParts {
        text: HashMap<&'static str, String>,
        folders: HashMap<&'static str, String>,
        elements: HashMap<&'static str, FakeElement>,
    }

    impl FakeElement {
        fn new(role: &str, parent: Option<&FakeElement>) -> Self {
            let mut parts = FakeParts::default();
            parts.text.insert("AXRole", role.into());
            parts
                .elements
                .extend(parent.map(|parent| ("AXParent", parent.clone())));
            Self(Rc::new(parts))
        }

        fn edit(mut self, edit: impl FnOnce(&mut FakeParts)) -> Self {
            edit(Rc::get_mut(&mut self.0).unwrap());
            self
        }

        fn text(self, attribute: &'static str, value: &str) -> Self {
            self.edit(|parts| drop(parts.text.insert(attribute, value.into())))
        }

        fn folder(self, attribute: &'static str, value: &str) -> Self {
            self.edit(|parts| drop(parts.folders.insert(attribute, value.into())))
        }
    }

    impl Element for FakeElement {
        fn text(&self, attribute: &str) -> Option<String> {
            self.0.text.get(attribute).cloned()
        }

        fn folder(&self, attribute: &str, _reject_packages: bool) -> Option<String> {
            self.0.folders.get(attribute).cloned()
        }

        fn element(&self, attribute: &str) -> Option<Self> {
            self.0.elements.get(attribute).cloned()
        }
    }

    fn finder_window() -> Option<Window> {
        Some(window(9, "Finder", CGRect::ZERO))
    }

    #[test]
    fn a_folder_under_the_pointer_wins_over_the_window() {
        let window = FakeElement::new("AXWindow", None).folder("AXDocument", "/shown");
        let row = FakeElement::new("AXRow", Some(&window)).folder("AXURL", "/hovered");
        let cell = FakeElement::new("AXCell", Some(&row));
        let label = FakeElement::new("AXStaticText", Some(&cell));
        for element in [&row, &cell, &label] {
            assert_eq!(
                ask_finder_element(element, finder_window),
                Answer::Target(folder("/hovered".into()))
            );
        }
        // Too deep to be the hovered item.
        let deep = FakeElement::new("AXImage", Some(&label));
        assert_eq!(
            ask_finder_element(&deep, finder_window),
            Answer::Target(folder("/shown".into()))
        );
    }

    #[test]
    fn a_window_without_a_document_is_looked_up_in_finder() {
        let window = FakeElement::new("AXWindow", None);
        let list = FakeElement::new("AXOutline", Some(&window));
        let answer = Answer::AskFinder(finder_window().unwrap());
        assert_eq!(ask_finder_element(&list, finder_window), answer);
        assert_eq!(ask_finder_element(&window, finder_window), answer);
        // Finder's window is not on screen at that point after all.
        assert_eq!(ask_finder_element(&list, || None), Answer::Unknown);
    }

    #[test]
    fn the_desktop_is_recognized() {
        let area = FakeElement::new("AXScrollArea", None).text("AXDescription", "Desktop");
        let icon = FakeElement::new("AXImage", Some(&area));
        for element in [&area, &icon] {
            assert_eq!(
                ask_finder_element(element, || None),
                Answer::Target(desktop())
            );
            assert_eq!(ask_finder_element(element, finder_window), Answer::Unknown);
        }
        let window = FakeElement::new("AXWindow", None).text("AXSubrole", "AXDesktop");
        let icon = FakeElement::new("AXImage", Some(&window));
        assert_eq!(
            ask_finder_element(&icon, || None),
            Answer::Target(desktop())
        );
        let other = FakeElement::new("AXScrollArea", None).text("AXDescription", "list");
        assert_eq!(ask_finder_element(&other, || None), Answer::Unknown);
    }
}
