//! CoreGraphics' virtual display. Its Objective-C classes are exported but not in any public
//! header, so they are looked up, and their methods checked, before the first use.

use objc2::encode::{EncodeArguments, EncodeReturn};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{msg_send, sel};
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSArray, NSString};
use remota_core::traits::DisplayId;
use remota_core::{PlatformError, Result, brand};

use super::settings::VirtualSpec;

const MAX_PIXELS: u32 = 8192;
const SIZE_IN_MILLIMETERS: CGSize = CGSize::new(520.0, 325.0);
/// "RM". macOS keys the saved arrangement on vendor, product and serial number, so this must
/// differ from TailRemote's "TV".
const VENDOR_ID: u32 = 0x524D;
const PRODUCT_ID: u32 = 1;
const SERIAL_NUMBER: u32 = 1;

/// A connected virtual monitor. Dropping the last reference disconnects it.
pub(super) trait VirtualMonitor: Send + Sync {
    fn id(&self) -> DisplayId;
    /// Replaces the monitor's only mode, returning whether macOS took it. Main thread only.
    fn configure(&self, spec: &VirtualSpec) -> bool;
}

pub(super) fn display_name() -> String {
    format!("{} Display", brand::APP_NAME)
}

#[derive(Clone, Copy)]
struct Classes {
    descriptor: &'static AnyClass,
    mode: &'static AnyClass,
    settings: &'static AnyClass,
    display: &'static AnyClass,
}

impl Classes {
    fn find() -> Option<Self> {
        let classes = Self {
            descriptor: AnyClass::get(c"CGVirtualDisplayDescriptor")?,
            mode: AnyClass::get(c"CGVirtualDisplayMode")?,
            settings: AnyClass::get(c"CGVirtualDisplaySettings")?,
            display: AnyClass::get(c"CGVirtualDisplay")?,
        };
        classes.have_expected_methods().then_some(classes)
    }

    fn have_expected_methods(&self) -> bool {
        type Object = *const AnyObject;
        type Created = *mut AnyObject;
        let numbers = [
            sel!(setVendorID:),
            sel!(setProductID:),
            sel!(setSerialNum:),
            sel!(setMaxPixelsWide:),
            sel!(setMaxPixelsHigh:),
        ];
        numbers
            .into_iter()
            .all(|name| has::<(u32,), ()>(self.descriptor, name))
            && has::<(Object,), ()>(self.descriptor, sel!(setDispatchQueue:))
            && has::<(Object,), ()>(self.descriptor, sel!(setName:))
            && has::<(CGSize,), ()>(self.descriptor, sel!(setSizeInMillimeters:))
            && has::<(u32, u32, f64), Created>(self.mode, sel!(initWithWidth:height:refreshRate:))
            && has::<(Object,), ()>(self.settings, sel!(setModes:))
            && has::<(u32,), ()>(self.settings, sel!(setHiDPI:))
            && has::<(Object,), Created>(self.display, sel!(initWithDescriptor:))
            && has::<(Object,), Bool>(self.display, sel!(applySettings:))
            && has::<(), u32>(self.display, sel!(displayID))
    }
}

fn has<A: EncodeArguments, R: EncodeReturn>(class: &AnyClass, name: Sel) -> bool {
    class.verify_sel::<A, R>(name).is_ok()
}

pub(super) struct MacVirtualMonitor {
    classes: Classes,
    display: Retained<AnyObject>,
}

// SAFETY: the monitor is created and configured on the main thread only, and released there too
// unless its `MacDisplays` is dropped elsewhere, which reference counting allows. The one other call
// reads the display id, which is fixed when the monitor is created.
unsafe impl Send for MacVirtualMonitor {}
// SAFETY: as above.
unsafe impl Sync for MacVirtualMonitor {}

impl MacVirtualMonitor {
    /// Connects a new monitor, which shows up on the user's desktop. Main thread only.
    pub fn connect() -> Result<Self> {
        let classes = Classes::find().ok_or_else(|| {
            PlatformError::internal("This version of macOS does not support virtual displays.")
        })?;
        let name = NSString::from_str(&display_name());
        // SAFETY: `find` checked that each method exists with these argument and return types.
        // `new` and `alloc` return an owned object of the class they are sent to.
        let display: Option<Retained<AnyObject>> = unsafe {
            let descriptor: Retained<AnyObject> = msg_send![classes.descriptor, new];
            let _: () = msg_send![&descriptor, setDispatchQueue: dispatch2::DispatchQueue::main()];
            let _: () = msg_send![&descriptor, setName: &*name];
            let _: () = msg_send![&descriptor, setVendorID: VENDOR_ID];
            let _: () = msg_send![&descriptor, setProductID: PRODUCT_ID];
            let _: () = msg_send![&descriptor, setSerialNum: SERIAL_NUMBER];
            let _: () = msg_send![&descriptor, setMaxPixelsWide: MAX_PIXELS];
            let _: () = msg_send![&descriptor, setMaxPixelsHigh: MAX_PIXELS];
            let _: () = msg_send![&descriptor, setSizeInMillimeters: SIZE_IN_MILLIMETERS];
            let display: Allocated<AnyObject> = msg_send![classes.display, alloc];
            msg_send![display, initWithDescriptor: &*descriptor]
        };
        let display = display.ok_or_else(activation_error)?;
        Ok(Self { classes, display })
    }
}

impl VirtualMonitor for MacVirtualMonitor {
    fn id(&self) -> DisplayId {
        // SAFETY: a checked getter.
        unsafe { msg_send![&self.display, displayID] }
    }

    fn configure(&self, spec: &VirtualSpec) -> bool {
        let (Ok(width), Ok(height)) = (u32::try_from(spec.width), u32::try_from(spec.height))
        else {
            return false;
        };
        // SAFETY: `find` checked these methods, and `modes` holds the class it expects.
        unsafe {
            let mode: Allocated<AnyObject> = msg_send![self.classes.mode, alloc];
            let mode: Option<Retained<AnyObject>> = msg_send![mode, initWithWidth: width, height: height, refreshRate: spec.refresh_rate];
            let Some(mode) = mode else { return false };
            let settings: Retained<AnyObject> = msg_send![self.classes.settings, new];
            let _: () = msg_send![&settings, setHiDPI: u32::from(spec.hi_dpi)];
            let _: () = msg_send![&settings, setModes: &*NSArray::from_retained_slice(&[mode])];
            msg_send![&self.display, applySettings: &*settings]
        }
    }
}

pub(super) fn activation_error() -> PlatformError {
    PlatformError::internal("macOS could not activate the requested virtual display mode.")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only looks at the classes; creating a monitor would change the user's desktop.
    #[test]
    fn this_macos_has_the_private_classes() {
        // The classes live in CoreGraphics, which is only loaded if something from it is used.
        assert_ne!(objc2_core_graphics::CGMainDisplayID(), u32::MAX);
        let classes = Classes::find().expect("CGVirtualDisplay and friends");
        assert!(
            !has::<(u64,), ()>(classes.settings, sel!(setHiDPI:)),
            "types are checked"
        );
        assert!(!has::<(), ()>(classes.display, sel!(noSuchMethod)));
    }

    #[test]
    fn display_name_is_branded() {
        assert_eq!(display_name(), "Remota Display");
    }
}
