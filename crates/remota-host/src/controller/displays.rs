//! Adding and removing the virtual display, and changing display modes.

use remota_core::http::HostRequest;
use remota_core::json::{self as object, Object};
use remota_core::traits::DisplaySize;
use remota_core::{PlatformError, Result};
use serde_json::{Value, json};

use super::{HostController, four_parts};

const VIRTUAL: &str = "virtual";

impl HostController {
    pub(super) fn add_virtual_display(&self, req: &HostRequest) -> Result<Value> {
        let displays = &self.services.displays;
        let body = object::decode(&req.body)?;
        let (Some(width), Some(height), Some(hi_dpi)) = (
            object::int(&body, "width"),
            object::int(&body, "height"),
            object::bool(&body, "hiDPI"),
        ) else {
            return Err(PlatformError::new("Supply width, height and hiDPI.", 400));
        };
        let size = DisplaySize {
            width,
            height,
            hi_dpi,
            refresh_rate: refresh_rate(&body)?,
        };
        displays.validate_virtual_size(width, height, hi_dpi)?;
        self.display_changes.run(|| displays.set_virtual(size))?;
        *self.display_error.lock() = None;
        displays
            .resolve(VIRTUAL)
            .and_then(|id| displays.row(id))
            .ok_or_else(|| PlatformError::internal("The virtual display is unavailable."))
    }

    pub(super) fn remove_virtual_display(&self, id: &str) -> Result<Value> {
        let displays = &self.services.displays;
        if !displays
            .list()
            .iter()
            .any(|row| row["isVirtual"] == true && row["id"] == id)
        {
            return Err(PlatformError::new("Virtual display not found.", 404));
        }
        self.display_changes.run(|| displays.remove_virtual())?;
        Ok(json!({}))
    }

    pub(super) fn change_display_mode(&self, req: &HostRequest) -> Result<Value> {
        let displays = &self.services.displays;
        let id = four_parts(&req.path)
            .and_then(|[_, _, id, _]| displays.resolve(id))
            .ok_or_else(display_unavailable)?;
        let body = object::decode(&req.body)?;
        let restore = object::opt_bool(&body, "restore")? == Some(true);
        let refresh_rate = refresh_rate(&body)?;
        let target = if restore {
            None
        } else {
            Some(requested_size(&body, refresh_rate)?)
        };
        if let Some(size) = target
            && displays.resolve(VIRTUAL) == Some(id)
        {
            displays.validate_virtual_size(size.width, size.height, size.hi_dpi)?;
        }
        self.display_changes.run(|| match target {
            Some(size) => displays.match_mode(id, size),
            None => displays.restore_mode(id),
        })?;
        self.services.media.refresh_display_geometry(id);
        displays.row(id).ok_or_else(display_unavailable)
    }
}

fn display_unavailable() -> PlatformError {
    PlatformError::new("This display is unavailable.", 404)
}

fn refresh_rate(body: &Object) -> Result<Option<f64>> {
    let rate = object::opt_double(body, "refreshRate")?;
    if rate.is_some_and(|rate| rate <= 0.0) {
        return Err(PlatformError::new("Invalid refreshRate.", 400));
    }
    Ok(rate)
}

fn requested_size(body: &Object, refresh_rate: Option<f64>) -> Result<DisplaySize> {
    // Read one after the other: a missing field hides a wrong type in the next one.
    let missing = || PlatformError::new("Supply width, height and hiDPI, or request restore.", 400);
    let width = object::opt_int(body, "width")?.ok_or_else(missing)?;
    let height = object::opt_int(body, "height")?.ok_or_else(missing)?;
    let hi_dpi = object::opt_bool(body, "hiDPI")?.ok_or_else(missing)?;
    if width <= 0 || height <= 0 {
        return Err(PlatformError::new(
            "The display size must be positive.",
            400,
        ));
    }
    Ok(DisplaySize {
        width,
        height,
        hi_dpi,
        refresh_rate,
    })
}
