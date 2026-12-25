//! QR codes in the window's style: square modules, and finder patterns with one rounded corner.

use std::ptr::NonNull;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::NSView;
use objc2_core_foundation::{CFRetained, CGFloat, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColor, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGLineJoin,
};
use objc2_core_image::{CIContext, CIFilter, kCIFormatRGBA8};
use objc2_foundation::{NSData, NSObjectNSKeyValueCoding, ns_string};
use objc2_quartz_core::{kCAFilterLinear, kCAFilterTrilinear, kCAGravityResizeAspect};

use crate::theme;

/// Pixels per side of the finished image: four per point on the card.
const CANVAS: usize = 352;
/// Modules per side of a finder pattern.
const FINDER: usize = 7;

/// Which modules of a QR code are dark, without the quiet zone around it.
struct Modules {
    side: usize,
    dark: Vec<bool>,
}

impl Modules {
    /// Lets Core Image encode `text` with the lowest error correction, one pixel per module.
    fn encode(text: &str) -> Option<Self> {
        // SAFETY: the filter takes any bytes and the documented level "L".
        let image = unsafe {
            let filter = CIFilter::QRCodeGenerator();
            let message = NSData::with_bytes(text.as_bytes());
            filter.setValue_forKey(Some(&message), ns_string!("inputMessage"));
            filter.setValue_forKey(Some(ns_string!("L")), ns_string!("inputCorrectionLevel"));
            filter.outputImage()?
        };
        // SAFETY: reading the extent has no requirements.
        let extent = unsafe { image.extent() };
        let side = extent.size.width as usize;
        if side < 21 || side != extent.size.height as usize {
            return None;
        }
        let mut pixels = vec![255u8; side * side * 4];
        // SAFETY: `pixels` holds `side` rows of `side` RGBA pixels, which is what is rendered.
        unsafe {
            CIContext::context().render_toBitmap_rowBytes_bounds_format_colorSpace(
                &image,
                NonNull::from(&mut pixels[..]).cast(),
                (side * 4) as isize,
                extent,
                kCIFormatRGBA8,
                CGColorSpace::new_device_rgb().as_deref(),
            );
        }
        Self::cropped(side, |x, y| pixels[(y * side + x) * 4] < 128)
    }

    /// Cuts away the light border. `None` unless a square of at least the smallest code remains.
    fn cropped(side: usize, is_dark: impl Fn(usize, usize) -> bool) -> Option<Self> {
        let dark = (0..side * side)
            .map(|i| (i % side, i / side))
            .filter(|&(x, y)| is_dark(x, y));
        let (mut min, mut max) = ((side, side), (0, 0));
        for (x, y) in dark {
            min = (min.0.min(x), min.1.min(y));
            max = (max.0.max(x), max.1.max(y));
        }
        let width = (max.0 + 1).checked_sub(min.0)?;
        let height = (max.1 + 1).checked_sub(min.1)?;
        if width < 21 || width != height {
            return None;
        }
        let dark = (0..width * width)
            .map(|i| is_dark(min.0 + i % width, min.1 + i / width))
            .collect();
        Some(Self { side: width, dark })
    }

    fn is_finder(&self, x: usize, y: usize) -> bool {
        let far = self.side - FINDER;
        (x < FINDER && y < FINDER) || (x >= far && y < FINDER) || (x < FINDER && y >= far)
    }

    /// Dark modules outside the finder patterns.
    fn data(&self) -> impl Iterator<Item = (usize, usize)> {
        let position = |i| (i % self.side, i / self.side);
        let dark = self.dark.iter().enumerate().filter(|(_, dark)| **dark);
        dark.map(move |(i, _)| position(i))
            .filter(|&(x, y)| !self.is_finder(x, y))
    }
}

/// Draws `text` as a QR code, dark on transparent. `None` when it is too long for one.
pub fn image(text: &str) -> Option<CFRetained<CGImage>> {
    draw(&Modules::encode(text)?)
}

fn draw(modules: &Modules) -> Option<CFRetained<CGImage>> {
    let space = CGColorSpace::new_device_rgb();
    // SAFETY: a null buffer makes Core Graphics allocate one that fits the size.
    let context = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            CANVAS,
            CANVAS,
            8,
            0,
            space.as_deref(),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }?;
    let context = Some(&*context);
    let side = modules.side;
    let module = CANVAS as CGFloat / side as CGFloat;
    let color = CGColor::new_srgb(0.11, 0.11, 0.13, 1.0);
    CGContext::set_allows_antialiasing(context, true);
    CGContext::set_should_antialias(context, true);
    CGContext::set_fill_color_with_color(context, Some(&color));
    CGContext::set_stroke_color_with_color(context, Some(&color));

    // Core Graphics counts rows from the bottom. Neighbours overlap a little, to leave no seams.
    const OVERLAP: CGFloat = 0.25;
    for (x, y) in modules.data() {
        let left = x as CGFloat * module - OVERLAP / 2.0;
        let bottom = (side - 1 - y) as CGFloat * module - OVERLAP / 2.0;
        CGContext::fill_rect(context, square(left, bottom, module + OVERLAP));
    }

    CGContext::set_line_join(context, CGLineJoin::Miter);
    CGContext::set_line_width(context, module);
    let far = (side - FINDER) as CGFloat * module;
    for (left, bottom, corner) in [
        (0.0, far, Corner::TopLeft),
        (far, far, Corner::TopRight),
        (0.0, 0.0, Corner::BottomLeft),
    ] {
        let at = |inset: CGFloat, modules: CGFloat| {
            square(
                left + inset * module,
                bottom + inset * module,
                modules * module,
            )
        };
        add_rounded_square(context, at(0.5, 6.0), corner, 2.0 * module);
        CGContext::stroke_path(context);
        add_rounded_square(context, at(2.0, 3.0), corner, module);
        CGContext::fill_path(context);
    }
    CGBitmapContextCreateImage(context)
}

fn square(left: CGFloat, bottom: CGFloat, side: CGFloat) -> CGRect {
    CGRect::new(CGPoint::new(left, bottom), CGSize::new(side, side))
}

/// The corner of a finder pattern that points away from the code.
#[derive(Clone, Copy, PartialEq)]
enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
}

fn add_rounded_square(context: Option<&CGContext>, rect: CGRect, round: Corner, radius: CGFloat) {
    let radius_at = |corner| if corner == round { radius } else { 0.0 };
    let (left, bottom) = (rect.origin.x, rect.origin.y);
    let (right, top) = (left + rect.size.width, bottom + rect.size.height);
    CGContext::move_to_point(context, left + radius_at(Corner::TopLeft), top);
    let turn = |at: (CGFloat, CGFloat), next: (CGFloat, CGFloat), radius| {
        CGContext::add_arc_to_point(context, at.0, at.1, next.0, next.1, radius);
    };
    turn((right, top), (right, bottom), radius_at(Corner::TopRight));
    turn((right, bottom), (left, bottom), 0.0);
    turn((left, bottom), (left, top), radius_at(Corner::BottomLeft));
    turn((left, top), (right, top), radius_at(Corner::TopLeft));
    CGContext::close_path(context);
}

/// A view that scales its image smoothly.
pub(crate) fn image_view(mtm: MainThreadMarker) -> Retained<NSView> {
    let view = theme::plain_view(mtm);
    view.setWantsLayer(true);
    if let Some(layer) = view.layer() {
        // SAFETY: these statics are constants in QuartzCore.
        unsafe {
            layer.setMagnificationFilter(kCAFilterLinear);
            layer.setMinificationFilter(kCAFilterTrilinear);
            layer.setContentsGravity(kCAGravityResizeAspect);
        }
    }
    view
}

pub(crate) fn set_image(view: &NSView, image: Option<&CGImage>) {
    if let Some(layer) = view.layer() {
        let contents: Option<&AnyObject> = image.map(AsRef::as_ref);
        // SAFETY: a `CGImage` is a valid layer content.
        unsafe { layer.setContents(contents) };
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_graphics::{CGDataProvider, CGImage as Image};

    use super::*;

    #[test]
    fn links_become_square_codes_with_three_finders() {
        let short = Modules::encode("HTTP://192.168.1.10:7444/T/A10B2C").unwrap();
        // Capitals fit the denser alphanumeric mode, so this stays a version 2 code.
        assert_eq!(short.side, 25);
        let long = Modules::encode("https://amys-macbook-pro.tail1234.ts.net:7443").unwrap();
        assert!(long.side > short.side && (long.side - 17) % 4 == 0);
        for modules in [short, long] {
            let far = modules.side - FINDER;
            for (left, top) in [(0, 0), (far, 0), (0, far)] {
                for i in 0..FINDER * FINDER {
                    let (x, y) = (i % FINDER, i / FINDER);
                    let ring = [x, y].iter().any(|v| *v == 0 || *v == FINDER - 1);
                    let core = (2..5).contains(&x) && (2..5).contains(&y);
                    let dark = modules.dark[(top + y) * modules.side + left + x];
                    assert_eq!(dark, ring || core, "{x} {y}");
                }
            }
            assert!(modules.data().all(|(x, y)| !modules.is_finder(x, y)));
        }
    }

    #[test]
    fn only_square_codes_are_cropped() {
        let filled = |width: usize, height: usize| {
            Modules::cropped(40, move |x, y| {
                (3..3 + width).contains(&x) && (4..4 + height).contains(&y)
            })
        };
        assert_eq!(filled(21, 21).unwrap().side, 21);
        assert!(filled(21, 22).is_none() && filled(20, 20).is_none() && filled(0, 0).is_none());
    }

    #[test]
    fn text_beyond_the_largest_code_has_no_image() {
        assert!(image(&"x".repeat(5000)).is_none());
    }

    #[test]
    fn image_matches_the_modules() {
        let modules = Modules::encode("https://mac.ts.net:7443").unwrap();
        let image = draw(&modules).unwrap();
        assert_eq!(
            (Image::width(Some(&image)), Image::height(Some(&image))),
            (CANVAS, CANVAS)
        );
        let bytes = CGDataProvider::data(Image::data_provider(Some(&image)).as_deref()).unwrap();
        let row = Image::bytes_per_row(Some(&image));
        let module = CANVAS as f64 / modules.side as f64;
        for i in 0..modules.side * modules.side {
            let (x, y) = (i % modules.side, i / modules.side);
            let middle = |v: usize| ((v as f64 + 0.5) * module) as usize;
            // SAFETY: nothing changes the data while this slice lives.
            let alpha = unsafe { bytes.as_bytes_unchecked() }[middle(y) * row + middle(x) * 4 + 3];
            // The outermost corner modules are rounded off.
            let last = modules.side - 1;
            let corner = [(0, 0), (last, 0), (0, last)].contains(&(x, y));
            assert_eq!(alpha > 127, modules.dark[i] && !corner, "{x} {y}");
        }
    }
}
