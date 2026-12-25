//! Starting, changing and ending viewing sessions.

use remota_core::direct::constant_time_eq;
use remota_core::http::HostRequest;
use remota_core::json::{self as object, Object};
use remota_core::peers::TailLink;
use remota_core::traits::{OfferAnswer, OfferRequest, SessionAccess, StreamUpdate};
use remota_core::{PlatformError, Result, brand};
use serde_json::{Value, json};

use super::{HostController, four_parts, unknown_endpoint};
use crate::direct::normalize_client_ip;

const FRAME_RATES: [i64; 4] = [30, 60, 90, 120];
/// HEVC level 3.0, as `general_level_idc`. A viewer that claims less is not believed.
const MIN_HEVC_LEVEL: i64 = 90;
const MIN_CAPTURE_SIDE: i64 = 320;
const MAX_CLIENT_ID_LENGTH: usize = 64;

impl HostController {
    pub(super) fn offer(&self, req: &HostRequest) -> Result<Value> {
        if req.direct {
            self.check_direct_token(req)?;
        }
        if self.is_same_device(req, self.services.tailnet.access().as_ref()) {
            let message = format!(
                "This is your own Mac. Choose another desktop from the {} menu.",
                brand::APP_NAME
            );
            return Err(PlatformError::new(message, 409));
        }
        let media = &self.services.media;
        let answer = self
            .answer_offer(req)
            .inspect_err(|error| media.set_last_session_error(Some(error.message.clone())))?;
        // LAN mode may have changed since the first check, too early for `end_direct_viewers` to
        // find this session.
        if req.direct
            && let Err(expired) = self.check_direct_token(req)
        {
            media.close(&answer.session_id);
            return Err(expired);
        }
        Ok(json!({ "sessionID": answer.session_id, "sdp": answer.sdp }))
    }

    fn check_direct_token(&self, req: &HostRequest) -> Result<()> {
        let config = self.direct_config();
        let matches = req
            .direct_token
            .as_deref()
            .is_some_and(|token| constant_time_eq(token, &config.token));
        if config.enabled && matches {
            Ok(())
        } else {
            Err(PlatformError::new("Direct access has expired.", 401))
        }
    }

    fn answer_offer(&self, req: &HostRequest) -> Result<OfferAnswer> {
        self.services.system.wake_display();
        let offer = self.parse_offer(req)?;
        let link = self.link_to_viewer(req)?;
        self.services.media.answer(OfferRequest {
            host_ips: link.host_ips,
            viewer: link.viewer,
            direct: req.direct,
            owner_client_ip: req.client_ip.as_deref().and_then(normalize_client_ip),
            ..offer
        })
    }

    fn link_to_viewer(&self, req: &HostRequest) -> Result<TailLink> {
        if !req.direct {
            return self.services.tailnet.link_from(req.client_ip.as_deref());
        }
        let host_ip = self
            .services
            .addresses
            .resolve_host_ip(req.host_header.as_deref(), req.client_ip.as_deref())
            .ok_or_else(|| {
                PlatformError::internal("No active IPv4 interface available for Direct Network.")
            })?;
        Ok(TailLink {
            host_ips: vec![host_ip],
            viewer: None,
        })
    }

    /// The part of the offer that is in the request body.
    fn parse_offer(&self, req: &HostRequest) -> Result<OfferRequest> {
        let body = object::decode(&req.body)?;
        let (Some(sdp), Some(display), Some(fps), Some(audio)) = (
            object::string(&body, "sdp"),
            object::string(&body, "displayID"),
            object::int(&body, "fps"),
            object::bool(&body, "audio"),
        ) else {
            return Err(PlatformError::new("Invalid offer payload.", 400));
        };
        let display = self
            .services
            .displays
            .resolve(display)
            .ok_or_else(|| PlatformError::new("This display is unavailable.", 404))?;
        let fps = frame_rate(fps)?;
        let max_bitrate_mbps = object::opt_int(&body, "maxBitrateMbps")?;
        let show_cursor = object::opt_bool(&body, "showCursor")? == Some(true);
        let codec = object::opt_string(&body, "codec")?;
        let preferred_codec = object::opt_string(&body, "preferredCodec")?;
        let hevc_level =
            object::opt_int(&body, "hevcLevel")?.filter(|level| *level >= MIN_HEVC_LEVEL);
        let max_capture_size = max_capture_size(&body)?;
        // Frame traces are a tool for developing the original; the flag is only checked.
        object::opt_bool(&body, "trace")?;
        let switch_direction =
            object::opt_bool(&body, "switchDirection")? == Some(true) && !req.direct;
        let client_id = object::opt_string(&body, "clientId")?
            .map(|id| {
                id.trim()
                    .chars()
                    .take(MAX_CLIENT_ID_LENGTH)
                    .collect::<String>()
            })
            .filter(|id| !id.is_empty());
        Ok(OfferRequest {
            sdp: sdp.to_owned(),
            display,
            fps,
            max_bitrate_mbps,
            show_cursor,
            codec,
            preferred_codec,
            hevc_level,
            max_capture_size,
            audio,
            switch_direction,
            client_id,
            ..Default::default()
        })
    }

    /// Refuses a session that belongs to another viewer. An unknown one is left to the caller.
    fn authorize_session(&self, req: &HostRequest, id: &str) -> Result<()> {
        if req.local {
            return Ok(());
        }
        let caller = req.client_ip.as_deref().and_then(normalize_client_ip);
        match self
            .services
            .media
            .session_access(id, caller.as_deref(), req.direct)
        {
            SessionAccess::Forbidden => Err(PlatformError::new("Session access denied.", 403)),
            SessionAccess::Allowed | SessionAccess::NotFound => Ok(()),
        }
    }

    pub(super) fn close_session(&self, req: &HostRequest, id: &str) -> Result<Value> {
        self.authorize_session(req, id)?;
        self.services.media.close(id);
        Ok(json!({}))
    }

    pub(super) fn session_stats(&self, req: &HostRequest) -> Result<Value> {
        let [_, _, id, _] = four_parts(&req.path).ok_or_else(session_closed)?;
        self.authorize_session(req, id)?;
        self.services.media.stats(id).ok_or_else(session_closed)
    }

    pub(super) fn change_session(&self, req: &HostRequest) -> Result<Value> {
        let [_, _, id, action] = four_parts(&req.path).ok_or_else(unknown_endpoint)?;
        if !matches!(action, "audio" | "stream" | "display") {
            return Err(unknown_endpoint());
        }
        self.authorize_session(req, id)?;
        let body = object::decode(&req.body)?;
        match action {
            "audio" => self.enable_audio(id, &body),
            "stream" => self.update_stream(id, &body),
            _ => self.switch_display(id, &body),
        }
    }

    fn enable_audio(&self, id: &str, body: &Object) -> Result<Value> {
        let sdp = object::string(body, "sdp")
            .ok_or_else(|| PlatformError::new("Invalid audio offer.", 400))?;
        let answer = self
            .services
            .media
            .enable_audio(id, sdp)?
            .ok_or_else(session_closed)?;
        Ok(json!({ "sdp": answer }))
    }

    fn update_stream(&self, id: &str, body: &Object) -> Result<Value> {
        let changed = self
            .services
            .media
            .update_stream(id, stream_update(body)?)?;
        changed.then(|| json!({})).ok_or_else(session_closed)
    }

    fn switch_display(&self, id: &str, body: &Object) -> Result<Value> {
        let display = object::opt_string(body, "displayId")?
            .and_then(|display| self.services.displays.resolve(&display))
            .ok_or_else(|| PlatformError::new("Display not found.", 404))?;
        let changed = self
            .services
            .media
            .switch_display(id, display, stream_update(body)?)?;
        changed.then(|| json!({})).ok_or_else(session_closed)
    }
}

fn session_closed() -> PlatformError {
    PlatformError::new("Session closed.", 404)
}

fn frame_rate(fps: i64) -> Result<u32> {
    u32::try_from(fps)
        .ok()
        .filter(|_| FRAME_RATES.contains(&fps))
        .ok_or_else(|| PlatformError::new("Unsupported frame rate.", 400))
}

fn max_capture_size(body: &Object) -> Result<Option<(i64, i64)>> {
    let (width, height) = (
        object::opt_int(body, "maxWidth")?,
        object::opt_int(body, "maxHeight")?,
    );
    Ok(width
        .zip(height)
        .filter(|(width, height)| *width > 0 && *height > 0)
        .map(|(width, height)| (width.max(MIN_CAPTURE_SIDE), height.max(MIN_CAPTURE_SIDE))))
}

fn stream_update(body: &Object) -> Result<StreamUpdate> {
    let max_bitrate_mbps = object::opt_int(body, "maxBitrateMbps")?;
    let update_bitrate = object::opt_bool(body, "updateBitrate")? == Some(true);
    let fps = object::opt_int(body, "fps")?;
    let show_cursor = object::opt_bool(body, "showCursor")?;
    let fps = fps.map(frame_rate).transpose()?;
    Ok(StreamUpdate {
        max_bitrate_mbps,
        update_bitrate,
        fps,
        show_cursor,
    })
}
