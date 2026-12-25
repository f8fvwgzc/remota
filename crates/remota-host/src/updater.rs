//! The update API without an update feed: it answers, and always reports `idle` (ADR-005).

use std::cmp::Ordering;

use remota_core::brand;
use remota_core::traits::UpdateHost;
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateRelease {
    pub version: String,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    Available(UpdateRelease),
    Downloading {
        version: String,
        progress: f64,
    },
    Verifying,
    Installing,
    Error(String),
}

impl UpdateState {
    fn name(&self) -> &'static str {
        match self {
            Self::Idle | Self::Checking => "idle",
            Self::Available(_) => "available",
            Self::Downloading { .. } => "downloading",
            Self::Verifying => "verifying",
            Self::Installing => "installing",
            Self::Error(_) => "error",
        }
    }
}

/// The `update` object of `GET /api/status`. `last_available` is the release the state is about.
pub fn status_payload(
    current: &str,
    state: &UpdateState,
    last_available: Option<&UpdateRelease>,
) -> Value {
    let mut payload = Map::new();
    payload.insert("current".into(), current.into());
    payload.insert("state".into(), state.name().into());
    match state {
        UpdateState::Downloading { progress, .. } => {
            payload.insert("progress".into(), progress.clamp(0.0, 1.0).into());
        }
        UpdateState::Error(error) => {
            payload.insert("error".into(), error.as_str().into());
        }
        _ => {}
    }
    if let Some(release) = last_available.filter(|_| state.name() != "idle") {
        payload.insert("available".into(), release.version.as_str().into());
        if !release.notes.is_empty() {
            payload.insert("notes".into(), release.notes.as_str().into());
        }
    }
    Value::Object(payload)
}

/// Reads `1.2.3`, `v1.2` or `1.2.3-beta+5`; anything else is `None`.
pub fn parse_version(raw: &str) -> Option<Vec<i64>> {
    let raw = raw.trim();
    let raw = raw.strip_prefix(['v', 'V']).unwrap_or(raw);
    let numbers = raw.split(['-', '+']).next()?;
    numbers
        .split('.')
        .map(|part| {
            part.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| part.parse().ok())?
        })
        .collect()
}

/// Missing parts count as zero. False when either version cannot be read.
pub fn is_newer(remote: &str, local: &str) -> bool {
    let (Some(remote), Some(local)) = (parse_version(remote), parse_version(local)) else {
        return false;
    };
    let part = |version: &[i64], i| version.get(i).copied().unwrap_or(0);
    (0..remote.len().max(local.len()))
        .map(|i| part(&remote, i).cmp(&part(&local, i)))
        .find(|order| order.is_ne())
        == Some(Ordering::Greater)
}

/// Reports the running version and that there is nothing to install.
#[derive(Debug, Clone, Copy, Default)]
pub struct IdleUpdater;

impl UpdateHost for IdleUpdater {
    fn status_payload(&self) -> Value {
        status_payload(brand::VERSION, &UpdateState::Idle, None)
    }

    fn install_available(&self) -> bool {
        false
    }

    fn check(&self) -> Option<String> {
        Some("This build of Remota does not check for updates.".into())
    }
}

#[cfg(test)]
mod tests {
    use remota_core::control_frame::encode_host_update_payload;
    use serde_json::json;

    use super::*;

    #[test]
    fn version_comparison_is_strict() {
        for (remote, local, newer) in [
            ("2.0.0", "2.0.0", false),
            ("1.9.9", "2.0.0", false),
            ("2.0.1", "2.0.0", true),
            ("v2.1.0", "2.0.0", true),
            ("2.0.0", "", false),
            ("2.0.0", "unknown", false),
            ("2.0.0", "1..0", false),
            ("2.0.0", "garbage", false),
            ("garbage", "2.0.0", false),
            ("2.10", "2.9.9", true),
            ("2", "2.0.0", false),
            ("2.0.0.1", "2", true),
            (" V3.0.0-beta+7 ", "2.0.0", true),
            ("2.0.+1", "1.0.0", false),
            ("99999999999999999999.0", "1.0", false),
        ] {
            assert_eq!(is_newer(remote, local), newer, "{remote} > {local}");
        }
    }

    #[test]
    fn every_state_has_a_payload_the_viewer_understands() {
        let release = UpdateRelease {
            version: "2.1.0".into(),
            notes: "Fixes".into(),
        };
        let quiet = UpdateRelease {
            version: "2.1.0".into(),
            notes: String::new(),
        };
        let downloading = |progress| UpdateState::Downloading {
            version: "2.1.0".into(),
            progress,
        };
        let about = |state: &str| json!({ "current": "2.0.0", "state": state, "available": "2.1.0", "notes": "Fixes" });
        let with = |mut payload: Value, key: &str, value: Value| {
            payload[key] = value;
            payload
        };
        for (state, expected) in [
            (
                UpdateState::Idle,
                json!({ "current": "2.0.0", "state": "idle" }),
            ),
            (
                UpdateState::Checking,
                json!({ "current": "2.0.0", "state": "idle" }),
            ),
            (UpdateState::Available(release.clone()), about("available")),
            (
                downloading(0.5),
                with(about("downloading"), "progress", json!(0.5)),
            ),
            (
                downloading(1.5),
                with(about("downloading"), "progress", json!(1.0)),
            ),
            (UpdateState::Verifying, about("verifying")),
            (UpdateState::Installing, about("installing")),
            (
                UpdateState::Error("boom".into()),
                with(about("error"), "error", json!("boom")),
            ),
        ] {
            let payload = status_payload("2.0.0", &state, Some(&release));
            assert_eq!(payload, expected);
            assert!(encode_host_update_payload(&payload).is_some());
        }
        assert_eq!(
            status_payload("2.0.0", &UpdateState::Verifying, Some(&quiet)),
            json!({ "current": "2.0.0", "state": "verifying", "available": "2.1.0" })
        );
    }

    #[test]
    fn without_a_feed_there_is_nothing_to_install() {
        let updater = IdleUpdater;
        assert_eq!(
            updater.status_payload(),
            json!({ "current": brand::VERSION, "state": "idle" })
        );
        assert_eq!(
            updater.check().as_deref(),
            Some("This build of Remota does not check for updates.")
        );
        assert!(!updater.install_available());
    }
}
