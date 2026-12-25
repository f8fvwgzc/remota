//! The menu bar app: status menu, main window and start-up.

use std::cell::{Cell, OnceCell, RefCell};
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSEventModifierFlags,
    NSMenu, NSMenuDelegate, NSMenuItem, NSSquareStatusItemLength, NSStatusBar, NSStatusItem,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSNotification, NSString, ns_string,
};
use remota_core::brand;
use remota_core::traits::{MediaHost, TailnetHost};
use remota_macos::main_thread::run_async;
use remota_ui::{Hub, t};

use crate::desktop::Desktop;
use crate::host::Host;
use crate::network::NetworkMonitor;
use crate::wake::{self, WakeObserver};
use crate::{login_item, status_icon};

/// Marks the menu items that list other computers.
const PEER_ITEM_TAG: isize = 100;

thread_local! {
    /// Set on the main thread for as long as the app runs.
    static DELEGATE: OnceCell<Retained<AppDelegate>> = const { OnceCell::new() };
}

/// Runs the app until the user quits. `headless` starts without showing the window.
pub fn run(headless: bool) -> i32 {
    let Some(mtm) = MainThreadMarker::new() else {
        return 1;
    };
    let app = NSApplication::sharedApplication(mtm);
    let host = match Host::new(|| with_hub(Hub::refresh_local)) {
        Ok(host) => Arc::new(host),
        Err(error) => {
            log::error!("{} could not start: {error}", brand::APP_NAME);
            return 1;
        }
    };
    let delegate = AppDelegate::new(mtm, host, headless);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    DELEGATE.with(|slot| {
        let _ = slot.set(delegate);
    });
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.run();
    0
}

fn with_delegate(f: impl FnOnce(&AppDelegate) + Send + 'static) {
    run_async(move |_| {
        DELEGATE.with(|slot| {
            if let Some(delegate) = slot.get() {
                f(delegate);
            }
        });
    });
}

/// Runs `f` on the main thread if the window has been shown before.
pub fn with_hub(f: impl FnOnce(&Hub) + Send + 'static) {
    with_delegate(move |app| {
        if let Some(hub) = app.ivars().hub.get() {
            f(hub);
        }
    });
}

pub fn with_desktop(f: impl FnOnce(&Arc<Desktop>) + Send + 'static) {
    with_delegate(move |app| f(&app.ivars().desktop));
}

struct State {
    desktop: Arc<Desktop>,
    headless: bool,
    hub: OnceCell<Hub>,
    status_item: OnceCell<Retained<NSStatusItem>>,
    watchers: RefCell<Option<(Option<NetworkMonitor>, WakeObserver)>>,
    /// The status menu while it is open.
    open_menu: RefCell<Option<Retained<NSMenu>>>,
    /// Counts openings and closings, so that a late search result is dropped.
    menu_turn: Cell<u64>,
    /// Shown in the menu in place of an empty list.
    no_peers_text: RefCell<String>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and the class does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RemotaAppDelegate"]
    #[ivars = State]
    struct AppDelegate;

    // SAFETY: the protocol has no further requirements.
    unsafe impl NSObjectProtocol for AppDelegate {}

    // SAFETY: the signatures match the protocol's.
    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _: &NSNotification) {
            self.launch();
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _: &NSNotification) {
            self.next_menu_turn();
            self.ivars().desktop.host.quit();
            self.ivars().watchers.take();
        }

        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _: &NSApplication, _: bool) -> bool {
            self.show_window(true);
            false
        }
    }

    // SAFETY: the signatures match the protocol's.
    unsafe impl NSMenuDelegate for AppDelegate {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            self.fill_menu(menu);
        }

        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, menu: &NSMenu) {
            self.find_peers_for(menu);
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _: &NSMenu) {
            self.next_menu_turn();
            self.ivars().open_menu.take();
        }
    }

    impl AppDelegate {
        #[unsafe(method(openMainWindow:))]
        fn open_main_window(&self, _: Option<&AnyObject>) {
            self.show_window(true);
        }

        #[unsafe(method(connectAgain:))]
        fn connect_again(&self, _: Option<&AnyObject>) {
            let host = self.ivars().desktop.host.clone();
            std::thread::spawn(move || {
                host.sync_tailnet();
                with_hub(|hub| hub.refresh_peers(true));
            });
        }

        #[unsafe(method(openDesktop:))]
        fn open_desktop(&self, item: &NSMenuItem) {
            let id = item.representedObject().and_then(|id| id.downcast::<NSString>().ok());
            if let Some(id) = id {
                self.ivars().desktop.open(id.to_string(), item.title().to_string());
            }
        }
    }
);

impl AppDelegate {
    fn new(mtm: MainThreadMarker, host: Arc<Host>, headless: bool) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(State {
            desktop: Arc::new(Desktop::new(host)),
            headless,
            hub: OnceCell::new(),
            status_item: OnceCell::new(),
            watchers: RefCell::default(),
            open_menu: RefCell::default(),
            menu_turn: Cell::new(0),
            no_peers_text: RefCell::new(t("menu.looking", &[])),
        });
        // SAFETY: NSObject's plain initialiser.
        unsafe { msg_send![super(this), init] }
    }

    fn launch(&self) {
        let mtm = self.mtm();
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&main_menu(mtm)));
        self.add_status_item();
        login_item::enable_once();
        if !self.ivars().headless && !launched_at_login() {
            self.show_window(false);
        }

        let host = self.ivars().desktop.host.clone();
        let (network, woken) = (host.clone(), host.clone());
        *self.ivars().watchers.borrow_mut() = Some((
            NetworkMonitor::start(move || network.network_available()),
            wake::observe(move || woken.system_woke()),
        ));
        std::thread::spawn(move || {
            if host.open_ports().is_ok() {
                host.connect();
                with_hub(|hub| hub.refresh_peers(true));
            }
        });
    }

    fn add_status_item(&self) {
        let mtm = self.mtm();
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSSquareStatusItemLength);
        if let Some(button) = item.button(mtm) {
            button.setImage(Some(&status_icon::status_icon()));
            button.setToolTip(Some(&NSString::from_str(brand::APP_NAME)));
        }
        let menu = NSMenu::new(mtm);
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        item.setMenu(Some(&menu));
        let _ = self.ivars().status_item.set(item);
    }

    fn show_window(&self, refresh_peers: bool) {
        let desktop = &self.ivars().desktop;
        let hub = self
            .ivars()
            .hub
            .get_or_init(|| Hub::new(self.mtm(), desktop.clone()));
        desktop.show_opening();
        hub.show(refresh_peers);
    }

    // --- Status menu ---

    fn next_menu_turn(&self) -> u64 {
        let turn = self.ivars().menu_turn.get().wrapping_add(1);
        self.ivars().menu_turn.set(turn);
        turn
    }

    fn fill_menu(&self, menu: &NSMenu) {
        let host = &self.ivars().desktop.host;
        menu.removeAllItems();
        let title = host
            .startup_error()
            .unwrap_or_else(|| match host.tailnet.access() {
                None => t("menu.local", &[]),
                Some(_) => t(
                    "menu.connected",
                    &[("count", &host.media.session_count().to_string())],
                ),
            });
        menu.addItem(&self.item(&title, None, ""));
        menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        for item in self.peer_items() {
            menu.addItem(&item);
        }
        menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        menu.addItem(&self.item(&t("menu.open", &[]), Some(sel!(openMainWindow:)), ","));
        if host.tailnet.network_error().is_some() {
            let title = t("menu.connectTailscale", &[]);
            menu.addItem(&self.item(&title, Some(sel!(connectAgain:)), ""));
        }
        menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        menu.addItem(&quit_item(self.mtm()));
    }

    fn item(
        &self,
        title: &str,
        action: Option<objc2::runtime::Sel>,
        key: &str,
    ) -> Retained<NSMenuItem> {
        // SAFETY: every action used here is a method of this class that takes the sender.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(self.mtm()),
                &NSString::from_str(title),
                action,
                &NSString::from_str(key),
            )
        };
        if action.is_some() {
            // SAFETY: the delegate lives as long as the app.
            unsafe { item.setTarget(Some(self)) };
        }
        item
    }

    fn peer_items(&self) -> Vec<Retained<NSMenuItem>> {
        let desktop = &self.ivars().desktop;
        let peers = desktop.peers();
        let items: Vec<_> = if peers.is_empty() {
            vec![self.item(&self.ivars().no_peers_text.borrow(), None, "")]
        } else {
            peers
                .iter()
                .map(|peer| {
                    let name = [("name", peer.name.as_str())];
                    let title = if desktop.host.media.is_controlled_by(&peer.id) {
                        t("menu.controlling", &name)
                    } else if peer.available {
                        peer.name.clone()
                    } else {
                        t("menu.unavailable", &name)
                    };
                    let item = self.item(&title, peer.available.then(|| sel!(openDesktop:)), "");
                    // SAFETY: `openDesktop:` expects a string.
                    unsafe { item.setRepresentedObject(Some(&NSString::from_str(&peer.id))) };
                    item
                })
                .collect()
        };
        for item in &items {
            item.setTag(PEER_ITEM_TAG);
        }
        items
    }

    fn find_peers_for(&self, menu: &NSMenu) {
        let turn = self.next_menu_turn();
        *self.ivars().open_menu.borrow_mut() = Some(menu.retain());
        let desktop = self.ivars().desktop.clone();
        std::thread::spawn(move || {
            let found = desktop.find_peers();
            with_delegate(move |app| app.show_found_peers(turn, found));
        });
    }

    fn show_found_peers(
        &self,
        turn: u64,
        found: Result<Vec<remota_core::peers::DesktopPeer>, String>,
    ) {
        let state = self.ivars();
        let menu = state.open_menu.borrow().clone();
        let Some(menu) = menu.filter(|_| state.menu_turn.get() == turn) else {
            return;
        };
        let (peers, text) = match found {
            Ok(peers) => (peers, t("menu.noPeers", &[])),
            Err(error) => (Vec::new(), error),
        };
        state.desktop.set_peers(&peers);
        *state.no_peers_text.borrow_mut() = text;

        // The menu is open, so only its list of computers may change.
        let old: Vec<_> = menu
            .itemArray()
            .iter()
            .filter(|item| item.tag() == PEER_ITEM_TAG)
            .collect();
        let Some(first) = old.first().map(|item| menu.indexOfItem(item)) else {
            return;
        };
        let new = self.peer_items();
        if new.len() == old.len() {
            for (old, new) in old.iter().zip(&new) {
                old.setTitle(&new.title());
                // SAFETY: the same action, target and object as in `peer_items`.
                unsafe {
                    old.setAction(new.action());
                    old.setTarget(new.target().as_deref());
                    old.setRepresentedObject(new.representedObject().as_deref());
                }
            }
            return;
        }
        for item in &old {
            menu.removeItem(item);
        }
        for (offset, item) in (first..).zip(&new) {
            menu.insertItem_atIndex(item, offset);
        }
    }
}

fn quit_item(mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    let title = NSString::from_str(&t("menu.quit", &[]));
    // SAFETY: NSApplication implements `terminate:`, and an item without a target asks it.
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &title,
            Some(sel!(terminate:)),
            ns_string!("q"),
        )
    };
    item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
    item
}

/// Never visible for a menu bar app, but it makes Command-Q work in the window.
fn main_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    let app_menu = NSMenu::new(mtm);
    app_menu.addItem(&quit_item(mtm));
    let app_item = NSMenuItem::new(mtm);
    app_item.setSubmenu(Some(&app_menu));
    let menu = NSMenu::new(mtm);
    menu.addItem(&app_item);
    menu
}

/// Whether macOS started the app as a login item, which should not open the window.
fn launched_at_login() -> bool {
    /// `keyAEPropData` and `keyAELaunchedAsLogInItem`.
    const PROPERTY_DATA: u32 = u32::from_be_bytes(*b"prdt");
    const LOGIN_ITEM: u32 = u32::from_be_bytes(*b"lgit");
    let Some(event) = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent() else {
        return false;
    };
    // SAFETY: takes a four-character code and returns a descriptor or nil.
    let reason: Option<Retained<NSAppleEventDescriptor>> =
        unsafe { msg_send![&event, paramDescriptorForKeyword: PROPERTY_DATA] };
    reason.is_some_and(|reason| reason.enumCodeValue() == LOGIN_ITEM)
}
