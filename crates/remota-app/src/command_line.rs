//! The macOS side of the `remota` command.

use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSAlertStyle, NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSRunningApplication,
};
use objc2_foundation::{NSNotification, NSString};
use remota_core::brand;
use remota_core::peers::WakeResult;
use remota_core::settings::SettingsStore;
use remota_core::traits::TailnetHost;
use remota_host::cli::{self, CliEnv, CliPlatform};
use remota_host::direct::{DirectAddresses, qr_url, share_url};
use remota_macos::system::MacSystem;
use remota_tailnet::Tailnet;
use remota_tailnet::qr::QrCode;
use remota_ui::alert;
use serde_json::Value;

use crate::host::{Host, LocalAddresses};
use crate::network::NetworkMonitor;
use crate::{signals, wake};

pub struct MacPlatform;

/// Runs a `remota` command and returns the exit status.
pub fn run(args: &[String]) -> i32 {
    let env = CliEnv::new(&MacPlatform, &MacSystem, &LocalAddresses);
    cli::run(args, &env, &mut std::io::stdout(), &mut std::io::stderr())
}

fn other_copies() -> Vec<Retained<NSRunningApplication>> {
    let own_pid = std::process::id().cast_signed();
    NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(
        brand::BUNDLE_ID,
    ))
    .iter()
    .filter(|app| app.processIdentifier() != own_pid)
    .collect()
}

impl CliPlatform for MacPlatform {
    fn is_app_running(&self) -> bool {
        !other_copies().is_empty()
    }

    fn quit_app(&self) -> usize {
        other_copies().iter().filter(|app| app.terminate()).count()
    }

    fn serve(&self) -> i32 {
        serve()
    }

    fn is_tailscale_installed(&self) -> bool {
        tailnet().is_installed()
    }

    fn discover_peers(&self) -> remota_core::Result<Vec<Value>> {
        let tailnet = tailnet();
        tailnet.discover_peers(&tailnet.nodes()?)
    }

    fn wake(
        &self,
        target: &str,
        broadcast: Option<&str>,
        local_name: &str,
    ) -> remota_core::Result<WakeResult> {
        tailnet().wake(target, broadcast, local_name)
    }
}

fn tailnet() -> Tailnet {
    Tailnet::new(SettingsStore::default())
}

struct ServeEvents {
    opened: Box<dyn Fn()>,
    quit: Box<dyn Fn()>,
}

define_class!(
    /// Hears when the user opens the app while `serve` runs from its bundle. macOS then tells the
    /// running process instead of starting another.
    // SAFETY: NSObject has no subclassing requirements, and the class does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RemotaServeDelegate"]
    #[ivars = ServeEvents]
    struct ServeDelegate;

    // SAFETY: the protocol has no further requirements.
    unsafe impl NSObjectProtocol for ServeDelegate {}

    // SAFETY: the signature matches the protocol's.
    unsafe impl NSApplicationDelegate for ServeDelegate {
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _: &AnyObject, _: bool) -> bool {
            (self.ivars().opened)();
            false
        }

        /// `remota stop` and logging out end the process this way.
        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _: &NSNotification) {
            (self.ivars().quit)();
        }
    }
);

impl ServeDelegate {
    fn new(
        mtm: MainThreadMarker,
        opened: impl Fn() + 'static,
        quit: impl Fn() + 'static,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ServeEvents {
            opened: Box::new(opened),
            quit: Box::new(quit),
        });
        // SAFETY: NSObject's plain initialiser.
        unsafe { msg_send![super(this), init] }
    }
}

fn explain_serving(mtm: MainThreadMarker) {
    let title = format!("{} is running without a window", brand::APP_NAME);
    let text = format!(
        "It was started with “{} serve”. Press Control-C in that terminal, then open {} again.",
        brand::CLI_NAME,
        brand::APP_NAME
    );
    let button = ("OK", Some(alert::RETURN_KEY));
    let style = NSAlertStyle::Informational;
    alert::present(mtm, "serving", style, [&title, &text], &[button], drop);
}

/// Runs the host without a window until Control-C, or until it cannot open its port.
fn serve() -> i32 {
    let Some(mtm) = MainThreadMarker::new() else {
        return 1;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let host = match Host::new(|| {}) {
        Ok(host) => Arc::new(host),
        Err(error) => {
            eprintln!("{} could not start: {error}", brand::APP_NAME);
            return 1;
        }
    };
    let stopped = host.clone();
    let delegate = ServeDelegate::new(mtm, move || explain_serving(mtm), move || stopped.quit());
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    let quitting = host.clone();
    let watching = signals::on_quit(move || {
        quitting.quit();
        std::process::exit(0);
    });
    if let Err(error) = watching {
        log::warn!("Control-C will not clean up: {error}");
    }
    let network = host.clone();
    let _network = NetworkMonitor::start(move || network.network_available());
    let woken = host.clone();
    let _wake = wake::observe(move || woken.system_woke());
    std::thread::spawn(move || {
        if let Err(error) = host.open_ports() {
            eprintln!("{error}");
            std::process::exit(1);
        }
        print!("{}", invitation(&host));
        host.connect();
    });
    app.run();
    0
}

/// What to do on the other computer.
fn invitation(host: &Host) -> String {
    let direct = host.controller.direct_config();
    let address = LocalAddresses.interfaces().into_iter().next();
    let mut text = match (host.controller.direct_error(), address) {
        (Some(error), _) => format!("LAN mode could not start: {error}\n"),
        (None, Some(lan)) if direct.enabled => {
            let link = share_url(&lan.address, direct.port, &direct.token);
            let code = QrCode::encode(qr_url(&lan.address, direct.port, &direct.token).as_bytes());
            let code = code.map(|code| code.to_terminal()).unwrap_or_default();
            format!("Open this link on the other computer:\n\n  {link}\n\n{code}\n")
        }
        (None, None) if direct.enabled => "This Mac is not connected to a network.\n".into(),
        _ => {
            // Nothing puts the program on the user's PATH.
            let program = std::env::current_exe().unwrap_or_else(|_| brand::CLI_NAME.into());
            format!(
                "LAN mode is off. Turn it on in another terminal with:\n\n  '{}' direct on\n\n",
                program.display()
            )
        }
    };
    text.push_str("Press Control-C to stop.\n");
    text
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn opening_the_app_while_it_serves_gets_an_answer_and_stopping_it_cleans_up() {
        // SAFETY: the delegate is a plain object that never leaves this thread.
        let mtm = unsafe { MainThreadMarker::new_unchecked() };
        let events = Rc::new(RefCell::new(Vec::new()));
        let [opened, quit] = [events.clone(), events.clone()];
        let delegate = ServeDelegate::new(
            mtm,
            move || opened.borrow_mut().push("opened"),
            move || quit.borrow_mut().push("quit"),
        );
        let app: &AnyObject = &delegate;
        // SAFETY: the signature matches the protocol's, and the method ignores the application.
        let handled: bool = unsafe {
            msg_send![&*delegate, applicationShouldHandleReopen: app, hasVisibleWindows: false]
        };
        assert!(!handled);
        let name = NSString::from_str("test");
        // SAFETY: a notification may be made without an object.
        let ending = unsafe { NSNotification::notificationWithName_object(&name, None) };
        delegate.applicationWillTerminate(&ending);
        assert_eq!(*events.borrow(), ["opened", "quit"]);
    }
}
