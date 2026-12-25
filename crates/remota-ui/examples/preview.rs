//! Renders the window into PNG files without ever putting it on screen:
//! `cargo run -p remota-ui --example preview -- <folder> [language...]`
//!
//! With languages, such as `de fr`, every scene is rendered in each of them.

use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::*;
use objc2_foundation::{NSDictionary, NSSize};
use remota_core::direct::DirectNetworkConfig;
use remota_ui::*;

#[path = "../tests/support/mod.rs"]
mod support;
use support::{FakeData, FakeHost, peer, ready_mac, sample_peers, settle};

const SCALE: f64 = 2.0;

fn main() {
    let mtm = MainThreadMarker::new().expect("main thread");
    let mut args = std::env::args().skip(1);
    let folder = args.next().expect("usage: preview <folder> [language...]");
    let folder = Path::new(&folder);
    let languages: Vec<String> = args.collect();
    std::fs::create_dir_all(folder).expect("folder");
    screen::hold_back();
    NSApplication::sharedApplication(mtm);

    for (name, language, data) in scenes() {
        if languages.is_empty() {
            save_scene(mtm, &folder.join(name), language, data);
        }
        for language in &languages {
            let file = folder.join(format!("{name}-{language}"));
            save_scene(mtm, &file, language, data);
        }
    }
    lang::set_override(Some("en"));
    save_alerts(mtm, folder);
}

/// Adds `-light.png` and `-dark.png` to `file`.
fn save_scene(mtm: MainThreadMarker, file: &Path, language: &str, data: fn() -> FakeData) {
    lang::set_override(Some(language));
    for dark in [false, true] {
        let hub = Hub::new(mtm, Arc::new(FakeHost::new(data())));
        let window = hub.window();
        // SAFETY: these statics are constants in AppKit.
        let (look, suffix) = unsafe {
            if dark {
                (NSAppearanceNameDarkAqua, "-dark.png")
            } else {
                (NSAppearanceNameAqua, "-light.png")
            }
        };
        window.setAppearance(NSAppearance::appearanceNamed(look).as_deref());
        hub.refresh_peers(true);
        settle();
        window.layoutIfNeeded();
        let mut file = file.as_os_str().to_owned();
        file.push(suffix);
        save(window, Path::new(&file));
    }
}

/// The alerts and the port editor, which open beside the window.
fn save_alerts(mtm: MainThreadMarker, folder: &Path) {
    let hub = Hub::new(
        mtm,
        Arc::new(FakeHost::new(FakeData {
            tab: ShareTab::Direct,
            ..one_peer()
        })),
    );
    screen::take_shown();
    hub.present_error(ErrorReport {
        tag: "launch-at-login-error",
        title: t("alert.launchAtLoginFailed", &[]),
        summary: t("alert.launchAtLoginSummary", &[]),
        context: String::new(),
        raw_error: String::new(),
        status: String::new(),
    });
    let notes = "Faster streaming.\nFixes waking a sleeping Mac.".into();
    hub.present_available_update(&UpdateRelease {
        version: "0.2.0".into(),
        notes,
    });
    press(
        &hub.window().contentView().expect("content view"),
        "Direct Network Port :7444",
    );
    let mut names = ["alert-error", "alert-update", "port-editor"].into_iter();
    for shown in screen::take_shown() {
        let window = match shown {
            screen::Shown::Window(window) => window,
            screen::Shown::Popover(popover) => {
                let editor = popover.contentViewController().expect("editor");
                NSWindow::windowWithContentViewController(&editor)
            }
            other => panic!("unexpected {other:?}"),
        };
        let name = names.next().expect("three of them");
        save(&window, &folder.join(format!("{name}.png")));
    }
}

fn press(view: &NSView, label: &str) {
    if view
        .accessibilityLabel()
        .is_some_and(|spoken| spoken.to_string() == label)
    {
        view.accessibilityPerformPress();
    }
    view.subviews().iter().for_each(|view| press(&view, label));
}

type Scene = (&'static str, &'static str, fn() -> FakeData);

fn scenes() -> Vec<Scene> {
    vec![
        ("direct-on", "en", || FakeData {
            tab: ShareTab::Direct,
            ..one_peer()
        }),
        ("direct-off", "en", || {
            let mut data = FakeData {
                tab: ShareTab::Direct,
                ..one_peer()
            };
            data.local.direct = DirectNetworkConfig {
                enabled: false,
                ..data.local.direct
            };
            data
        }),
        ("direct-failed", "en", || {
            let mut data = FakeData {
                tab: ShareTab::Direct,
                ..one_peer()
            };
            data.local.direct_error = Some("Address already in use".into());
            data
        }),
        ("not-started-direct", "en", || not_started(ShareTab::Direct)),
        ("not-started-tailscale", "en", || {
            not_started(ShareTab::Tailscale)
        }),
        ("tailscale", "en", || FakeData {
            tab: ShareTab::Tailscale,
            ..one_peer()
        }),
        ("tailscale-error", "en", || {
            let error = "tailscale serve failed: exit status 1".to_owned();
            FakeData {
                tab: ShareTab::Tailscale,
                tailnet: TailnetStatus {
                    url: None,
                    error: Some(error.clone()),
                },
                found: Some(Err(error)),
                ..one_peer()
            }
        }),
        ("tailscale-https", "en", || {
            let error = "Enable HTTPS Certificates: https://login.tailscale.com/admin/dns";
            FakeData {
                tab: ShareTab::Tailscale,
                tailnet: TailnetStatus {
                    url: None,
                    error: Some(error.into()),
                },
                ..one_peer()
            }
        }),
        ("nothing-works", "en", || {
            let mut data = FakeData {
                tab: ShareTab::Direct,
                tailnet: TailnetStatus::default(),
                updater: UpdaterState::Error("Signature mismatch".into()),
                found: Some(Ok(Vec::new())),
                ..ready_mac()
            };
            data.local.direct_interfaces.clear();
            data.local.display_error = Some("No display could be captured".into());
            data
        }),
        ("permissions", "en", || {
            let mut data = one_peer();
            data.local.screen_recording = false;
            data.local.accessibility = false;
            data
        }),
        ("permissions-half", "en", || {
            let mut data = one_peer();
            data.local.accessibility = false;
            data
        }),
        ("peers", "en", || several_peers()),
        ("peers-german", "de", || FakeData {
            tab: ShareTab::Direct,
            ..several_peers()
        }),
        ("peers-japanese", "ja", || several_peers()),
        ("no-peers", "en", || FakeData {
            found: Some(Ok(Vec::new())),
            ..one_peer()
        }),
        ("updating", "en", || FakeData {
            updater: UpdaterState::Downloading {
                version: "0.2.0".into(),
                progress: 0.4,
            },
            ..one_peer()
        }),
        ("update-available", "en", || FakeData {
            updater: UpdaterState::Available(UpdateRelease {
                version: "0.2.0".into(),
                notes: "Faster streaming.".into(),
            }),
            ..one_peer()
        }),
    ]
}

fn not_started(tab: ShareTab) -> FakeData {
    let error =
        format!("{STARTUP_ERROR}another program uses port 17581. Quit it, then open Remota again.");
    let mut data = FakeData {
        tab,
        tailnet: TailnetStatus {
            url: None,
            error: Some(error.clone()),
        },
        found: Some(Ok(Vec::new())),
        ..ready_mac()
    };
    data.local.direct_error = Some(error);
    data
}

fn one_peer() -> FakeData {
    let studio = remota_core::peers::DesktopPeer {
        latency_ms: Some(12),
        ..peer("studio", "Studio Mac")
    };
    FakeData {
        found: Some(Ok(vec![studio])),
        ..ready_mac()
    }
}

fn several_peers() -> FakeData {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |now| now.as_secs_f64());
    let mut data = FakeData {
        found: Some(Ok(sample_peers(now))),
        ..ready_mac()
    };
    data.controlling.insert("laptop".into());
    data.local.connections = 1;
    data
}

/// Draws the whole window, with its title bar, at twice its size in points.
fn save(window: &NSWindow, file: &Path) {
    let content = window.contentView().expect("content view");
    // SAFETY: the window owns its frame view.
    let view = unsafe { content.superview() }.expect("frame view");
    let bounds = view.bounds();
    let pixels = |points: f64| (points * SCALE) as isize;
    // SAFETY: null planes make AppKit allocate a buffer for this common format.
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            pixels(bounds.size.width),
            pixels(bounds.size.height),
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            0,
            0,
        )
    }
    .expect("bitmap");
    bitmap.setSize(NSSize::new(bounds.size.width, bounds.size.height));
    view.cacheDisplayInRect_toBitmapImageRep(bounds, &bitmap);
    let properties = NSDictionary::new();
    // SAFETY: there are no properties to get wrong.
    let png: Option<Retained<_>> = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties)
    };
    std::fs::write(file, png.expect("png").to_vec()).expect("write");
}
