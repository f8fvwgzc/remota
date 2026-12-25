//! The menu bar icon: a smiling screen with a pointer, as an 18 pt template image.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_app_kit::{NSBezierPath, NSColor, NSImage, NSLineCapStyle};
use objc2_foundation::{NSPoint, NSSize, NSString};

/// One path segment in the artwork's coordinates.
enum Segment {
    Move(f64, f64),
    Line(f64, f64),
    /// Control point 1, control point 2, end point.
    Curve([f64; 6]),
    Close,
}
use Segment::{Close, Curve, Line, Move};

const BEZEL: &[Segment] = &[
    Move(326.0, 277.0),
    Line(698.0, 277.0),
    Curve([766.0, 277.0, 802.0, 312.0, 802.0, 380.0]),
    Line(802.0, 564.2),
    Curve([802.0, 582.8, 792.2, 594.6, 777.0, 589.14]),
    Curve([761.7, 583.65, 754.0, 578.8, 754.0, 562.2]),
    Line(754.0, 382.0),
    Curve([754.0, 347.0, 733.0, 325.0, 697.0, 325.0]),
    Line(327.0, 325.0),
    Curve([291.0, 325.0, 270.0, 347.0, 270.0, 382.0]),
    Line(270.0, 607.0),
    Curve([270.0, 642.0, 291.0, 664.0, 327.0, 664.0]),
    Line(534.8, 664.0),
    Curve([547.5, 664.0, 553.4, 671.9, 557.6, 687.0]),
    Curve([561.7, 701.75, 552.7, 712.0, 536.6, 712.0]),
    Line(326.0, 712.0),
    Curve([255.0, 712.0, 222.0, 678.0, 222.0, 607.0]),
    Line(222.0, 382.0),
    Curve([222.0, 312.0, 256.0, 277.0, 326.0, 277.0]),
    Close,
];
const EYES: &[Segment] = &[
    Move(374.0, 474.0),
    Line(374.0, 482.0),
    Move(634.0, 474.0),
    Line(634.0, 482.0),
];
const SMILE: &[Segment] = &[
    Move(468.0, 506.0),
    Curve([492.0, 534.0, 516.0, 534.0, 540.0, 506.0]),
];
const POINTER: &[Segment] = &[
    Move(566.0, 580.0),
    Curve([559.0, 559.0, 569.0, 552.0, 588.0, 559.0]),
    Line(772.0, 625.0),
    Curve([793.0, 632.0, 789.0, 652.0, 772.0, 656.0]),
    Line(723.0, 669.0),
    Line(766.0, 718.0),
    Curve([781.0, 735.0, 779.0, 753.0, 762.0, 766.0]),
    Curve([747.0, 778.0, 726.0, 776.0, 715.0, 763.0]),
    Line(666.0, 706.0),
    Line(642.0, 747.0),
    Curve([633.0, 763.0, 617.0, 761.0, 612.0, 745.0]),
    Close,
];

/// The artwork spans x 245.2..799 and y 294.4..785; fit it into 16 of the 18 points.
const SCALE: f64 = 16.0 / 554.0;
const LEFT: f64 = 1.0 - 245.2 * SCALE;
const TOP: f64 = (18.0 - 491.0 * SCALE) * 0.5 - 294.4 * SCALE;

/// Where a part of the artwork sits: scaled, then moved.
struct Placement {
    scale: f64,
    dx: f64,
    dy: f64,
}
const SCREEN: Placement = Placement {
    scale: 0.92,
    dx: 40.96,
    dy: 39.56,
};
const CURSOR: Placement = Placement {
    scale: 1.0,
    dx: 10.0,
    dy: 9.0,
};

impl Placement {
    fn point(&self, x: f64, y: f64) -> NSPoint {
        NSPoint::new(
            LEFT + SCALE * (self.dx + self.scale * x),
            TOP + SCALE * (self.dy + self.scale * y),
        )
    }

    fn path(&self, segments: &[Segment]) -> Retained<NSBezierPath> {
        let path = NSBezierPath::bezierPath();
        for segment in segments {
            match *segment {
                Move(x, y) => path.moveToPoint(self.point(x, y)),
                Line(x, y) => path.lineToPoint(self.point(x, y)),
                Curve([ax, ay, bx, by, x, y]) => path.curveToPoint_controlPoint1_controlPoint2(
                    self.point(x, y),
                    self.point(ax, ay),
                    self.point(bx, by),
                ),
                Close => path.closePath(),
            }
        }
        path
    }

    fn stroke(&self, segments: &[Segment], width: f64) {
        let path = self.path(segments);
        path.setLineWidth(width * self.scale * SCALE);
        path.setLineCapStyle(NSLineCapStyle::Round);
        path.stroke();
    }
}

pub fn status_icon() -> Retained<NSImage> {
    let draw = RcBlock::new(|_| {
        NSColor::blackColor().set();
        SCREEN.path(BEZEL).fill();
        SCREEN.stroke(EYES, 38.0);
        SCREEN.stroke(SMILE, 28.0);
        CURSOR.path(POINTER).fill();
        Bool::YES
    });
    let image = NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(18.0, 18.0), true, &draw);
    image.setTemplate(true);
    image.setAccessibilityDescription(Some(&NSString::from_str(remota_core::brand::APP_NAME)));
    image
}
