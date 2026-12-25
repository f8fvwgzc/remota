//! The clipboard, and dropping files onto the desktop.

use remota_core::http::HostRequest;
use remota_core::json::{self as object, Object};
use remota_core::traits::{ClipboardFile, DropPoint, DropResult};
use remota_core::{PlatformError, Result};
use serde_json::{Value, json};

use super::HostController;

impl HostController {
    pub(super) fn drop_target(&self, req: &HostRequest) -> Result<Value> {
        let point = if req.method == "POST" {
            self.drop_point(&object::decode(&req.body)?)
        } else {
            let number = |key| req.query.get(key).and_then(|text| text.parse().ok());
            self.point(
                number("x"),
                number("y"),
                req.query.get("display").map(String::as_str),
            )
        };
        let point =
            point.ok_or_else(|| PlatformError::new("Supply finite x and y coordinates.", 400))?;
        let target = self.services.drops.probe(point);
        if target.kind == "folder"
            && let Some(path) = &target.path
        {
            self.services.transfer.register_probed_folder(path);
        }
        Ok(target.to_value())
    }

    pub(super) fn set_clipboard(&self, req: &HostRequest) -> Result<Value> {
        let transfer = &self.services.transfer;
        let body = object::decode(&req.body)?;
        let (text, html) = (object::string(&body, "text"), object::string(&body, "html"));
        if text.is_some() || html.is_some() {
            transfer.set_clipboard_content(text, html)?;
            return Ok(json!({}));
        }
        let names = file_names(&body)
            .ok_or_else(|| PlatformError::new("Expected clipboard text, html, or files.", 400))?;
        if object::bool(&body, "paste") == Some(true)
            && let Some(point) = self.drop_point(&body)
        {
            let files = transfer.resolve_clipboard_files(&names)?;
            return Ok(drop_payload(self.drop_files(&files, point)));
        }
        transfer.set_clipboard_files(&names)?;
        Ok(json!({}))
    }

    /// Drops the files natively, or else copies them and pastes at the same place.
    fn drop_files(&self, files: &[ClipboardFile], point: DropPoint) -> DropResult {
        self.services.drops.drop_files(files, point, &|| {
            self.services.transfer.write_clipboard_files(files);
            self.services.drops.paste_at(point)
        })
    }

    fn drop_point(&self, body: &Object) -> Option<DropPoint> {
        self.point(
            object::double(body, "x"),
            object::double(body, "y"),
            object::string(body, "display"),
        )
    }

    /// A display that is not known means the main one.
    fn point(&self, x: Option<f64>, y: Option<f64>, display: Option<&str>) -> Option<DropPoint> {
        let (x, y) = (x.filter(|x| x.is_finite())?, y.filter(|y| y.is_finite())?);
        let displays = &self.services.displays;
        let display = display
            .and_then(|id| displays.resolve(id))
            .unwrap_or_else(|| displays.main_display());
        Some(DropPoint { x, y, display })
    }
}

fn file_names(body: &Object) -> Option<Vec<String>> {
    body.get("files")?
        .as_array()?
        .iter()
        .map(|name| name.as_str().map(str::to_owned))
        .collect()
}

fn drop_payload(result: DropResult) -> Value {
    if result.pending {
        json!({ "pasted": false, "dropped": false, "pending": true })
    } else {
        json!({ "pasted": result.pasted, "dropped": result.dropped })
    }
}
