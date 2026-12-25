//! The display list, display modes and the virtual display.
//!
//! Everything that changes a display or the saved settings runs in steps on the main thread, so
//! steps never overlap. While a virtual display change waits between steps, `configuring` keeps
//! a second one out.

mod mode;
mod native;
mod settings;
mod virtual_monitor;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::time::Duration;

use objc2_core_foundation::CGPoint;
use parking_lot::Mutex;
use remota_core::settings::SettingsStore;
use remota_core::traits::{DisplayHost, DisplayId, DisplaySize};
use remota_core::{PlatformError, Result, json};
use serde_json::{Value, json};

use crate::main_thread;
use mode::{DisplayMode, OfferedMode, choose, compatible_sizes, find_saved, scale_factor};
use native::{CoreGraphics, DisplaySystem};
use settings::{
    DisplaySettings, VIRTUAL_KEY, VirtualSpec, is_size_allowed, normalized_size, size_error,
    validated_size, virtual_rate,
};
use virtual_monitor::{VirtualMonitor, activation_error, display_name};

const NO_DISPLAY: DisplayId = 0;
const NIL_UUID: &str = "00000000-0000-0000-0000-000000000000";

const ACTIVATE_ATTEMPTS: usize = 5;
const ACTIVATE_RETRY: Duration = Duration::from_millis(100);
/// macOS publishes the modes of a virtual display a moment after they are set.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(3);
const PUBLISH_POLL: Duration = Duration::from_millis(50);

#[derive(Default)]
struct State {
    monitor: Option<Arc<dyn VirtualMonitor>>,
    configuring: bool,
    settings: DisplaySettings,
    /// Whether `settings` holds what the file had. Saving before that would lose it.
    loaded: bool,
}

/// The macOS [`DisplayHost`].
///
/// Changes to the virtual display wait for macOS for up to a few seconds, so make them from a
/// worker thread: on the main thread they would hold up the events they wait for.
pub struct MacDisplays {
    system: Box<dyn DisplaySystem>,
    store: SettingsStore,
    state: Mutex<State>,
}

impl Default for MacDisplays {
    fn default() -> Self {
        Self::new(SettingsStore::default())
    }
}

/// What must survive the wait for a virtual display to come up.
struct VirtualChange<'a> {
    _configuring: Configuring<'a>,
    monitor: Arc<dyn VirtualMonitor>,
    spec: VirtualSpec,
    origin: CGPoint,
    /// Where the other displays were, and their modes, which macOS may change on its own.
    positions: HashMap<DisplayId, CGPoint>,
    modes: HashMap<DisplayId, OfferedMode>,
}

/// What going back to a display's original mode takes.
enum Undo {
    /// Remota has not changed this display.
    Nothing,
    /// The display is not to be touched, only the record of the change dropped.
    Forget,
    SwitchTo(DisplayMode),
}

/// Keeps other virtual display changes out until dropped.
struct Configuring<'a>(&'a Mutex<State>);

impl<'a> Configuring<'a> {
    fn start(state: &'a Mutex<State>) -> Result<Self> {
        if std::mem::replace(&mut state.lock().configuring, true) {
            Err(change_in_progress())
        } else {
            Ok(Self(state))
        }
    }
}

impl Drop for Configuring<'_> {
    fn drop(&mut self) {
        self.0.lock().configuring = false;
    }
}

fn unavailable() -> PlatformError {
    PlatformError::new("This display is unavailable.", 404)
}

fn change_in_progress() -> PlatformError {
    PlatformError::new("A virtual display change is in progress.", 409)
}

/// Sets the best refresh rate `configure` accepts, falling back from 120 to 60 Hz.
fn configure_virtual(
    spec: VirtualSpec,
    configure: impl Fn(&VirtualSpec) -> bool,
) -> Result<VirtualSpec> {
    let wanted = VirtualSpec {
        refresh_rate: virtual_rate(Some(spec.refresh_rate)),
        ..spec
    };
    let slower = VirtualSpec {
        refresh_rate: 60.0,
        ..wanted
    };
    if configure(&wanted) {
        Ok(wanted)
    } else if wanted.refresh_rate > 60.0 && configure(&slower) {
        Ok(slower)
    } else {
        Err(activation_error())
    }
}

/// The offered mode for a virtual display. `strict` insists on its refresh rate.
fn published(offered: &[OfferedMode], spec: &VirtualSpec, strict: bool) -> Option<OfferedMode> {
    let matches: Vec<_> = offered
        .iter()
        .filter(|o| spec.has_size_of(&o.mode))
        .collect();
    let usable: Vec<_> = matches.iter().copied().filter(|o| o.usable).collect();
    let pool = if usable.is_empty() { matches } else { usable };
    let same_rate = pool
        .iter()
        .find(|o| (o.mode.refresh_rate - spec.refresh_rate).abs() < 1.0);
    let unspecified_rate = || {
        let counts = spec.refresh_rate <= 60.0;
        pool.iter().find(|o| counts && o.mode.refresh_rate == 0.0)
    };
    let any_rate = || pool.first().filter(|_| !strict);
    let found = same_rate.or_else(unspecified_rate).or_else(any_rate);
    found.map(|o| (*o).clone())
}

impl MacDisplays {
    pub fn new(store: SettingsStore) -> Self {
        Self::with_system(Box::new(CoreGraphics), store)
    }

    fn with_system(system: Box<dyn DisplaySystem>, store: SettingsStore) -> Self {
        Self {
            system,
            store,
            state: Mutex::default(),
        }
    }

    fn on_main<'a, R: Send>(&'a self, step: impl FnOnce(&'a Self) -> R + Send) -> R {
        main_thread::run_sync(|_| step(self))
    }

    fn virtual_id(&self) -> Option<DisplayId> {
        // Not on a clone: that could end up as the last reference, away from the main thread.
        let state = self.state.lock();
        state.monitor.as_ref().map(|monitor| monitor.id())
    }

    fn settings(&self) -> DisplaySettings {
        self.state.lock().settings.clone()
    }

    fn current_mode(&self, id: DisplayId) -> Option<DisplayMode> {
        self.system.current_mode(id).map(|offered| offered.mode)
    }

    /// Saves the changed settings, and keeps them in memory only if that worked.
    fn change_settings(&self, change: impl FnOnce(&mut DisplaySettings)) -> Result<()> {
        let loaded = self.state.lock().loaded;
        if !loaded && let Err(error) = self.load_settings() {
            log::warn!("replacing unreadable display settings: {error}");
        }
        let mut next = self.settings();
        change(&mut next);
        self.store.update(|root| next.write_to(root))?;
        self.state.lock().settings = next;
        Ok(())
    }

    fn enumerated(&self) -> Vec<DisplayId> {
        let mut seen = HashSet::new();
        let active = self.system.active().into_iter();
        let mut ids: Vec<_> = active
            .filter(|id| self.system.mirror_source(*id) == NO_DISPLAY && seen.insert(*id))
            .collect();
        if ids.is_empty() {
            let screens = self.system.screens().into_iter();
            ids.extend(screens.map(|(id, _)| id).filter(|id| seen.insert(*id)));
        }
        let main = self.system.main_display();
        if let Some(index) = ids.iter().position(|id| *id == main) {
            ids[..=index].rotate_right(1);
        }
        if let Some(id) = self.virtual_id()
            && !seen.contains(&id)
            && self.system.online().contains(&id)
        {
            ids.push(id);
        }
        ids
    }

    /// An id that stays the same across restarts, as far as macOS can tell displays apart.
    pub fn stable_id(&self, id: DisplayId) -> String {
        if Some(id) == self.virtual_id() {
            return VIRTUAL_KEY.into();
        }
        let online = self.system.online().contains(&id);
        let uuid = online.then(|| self.system.uuid(id)).flatten();
        uuid.filter(|uuid| uuid != NIL_UUID)
            .unwrap_or_else(|| format!("display-{id}"))
    }

    fn row_named(&self, id: DisplayId, screens: &[(DisplayId, String)]) -> Option<Value> {
        let current = self.system.current_mode(id)?;
        let mode = current.mode;
        let key = self.stable_id(id);
        let is_virtual = Some(id) == self.virtual_id();
        let name = screens
            .iter()
            .find(|(screen, _)| *screen == id)
            .map(|(_, name)| name.clone());
        let fallback = || {
            if is_virtual {
                display_name()
            } else {
                "Display".into()
            }
        };
        let swap = mode.is_rotated_in(self.system.bounds(id).size);
        let turned = |across: i64, down: i64| if swap { (down, across) } else { (across, down) };
        let (width, height) = turned(mode.width, mode.height);
        let (pixel_width, pixel_height) = turned(mode.pixel_width, mode.pixel_height);
        let can_restore = self
            .settings()
            .original(&key)
            .is_some_and(|original| !original.matches(&mode));
        let mut row = json!({
            "id": key,
            "name": name.unwrap_or_else(fallback),
            "width": width,
            "height": height,
            "pixelWidth": pixel_width,
            "pixelHeight": pixel_height,
            "refreshRate": mode.refresh_rate,
            "primary": id == self.system.main_display(),
            "isVirtual": is_virtual,
            "canRestore": can_restore,
        });
        if !is_virtual {
            row["modes"] = json!(compatible_sizes(&mode, &self.system.modes(id), swap));
        }
        Some(row)
    }

    // --- Virtual display ---

    /// Creates or changes the virtual display as `plan` decides; `None` means there is nothing to
    /// do. `finish` gets what macOS accepted, which may be slower, and what `plan` kept for it.
    ///
    /// `plan` runs in the step that starts the change and `finish` in the one that ends it, so
    /// neither can see the display removed or changed by someone else.
    fn change_virtual<T: Send>(
        &self,
        plan: impl FnOnce(&Self) -> Result<Option<(VirtualSpec, T)>> + Send,
        finish: impl FnOnce(&Self, VirtualSpec, T) -> Result<()> + Send,
    ) -> Result<()> {
        let begun = self.on_main(|displays| {
            let Some((spec, kept)) = plan(displays)? else {
                return Ok(None);
            };
            Ok::<_, PlatformError>(Some((displays.begin_virtual(spec)?, kept)))
        })?;
        let Some((change, kept)) = begun else {
            return Ok(());
        };
        let activated = self.activate_virtual(&change);
        // Also after a failure: dropping `change` disconnects a monitor that did not come up, which
        // has to happen on the main thread.
        self.on_main(move |displays| {
            activated?;
            displays.finish_virtual(&change)?;
            finish(displays, change.spec, kept)
        })
    }

    fn begin_virtual(&self, spec: VirtualSpec) -> Result<VirtualChange<'_>> {
        let configuring = Configuring::start(&self.state)?;
        if !is_size_allowed(spec.width, spec.height, spec.hi_dpi) {
            return Err(size_error(spec.hi_dpi, 500));
        }
        let existing = self.state.lock().monitor.clone();
        let existing_id = existing.as_ref().map(|monitor| monitor.id());
        let others: Vec<_> = self
            .enumerated()
            .into_iter()
            .filter(|id| Some(*id) != existing_id)
            .collect();
        let bounds: Vec<_> = others
            .iter()
            .map(|id| (*id, self.system.bounds(*id)))
            .collect();
        let right_edge = bounds
            .iter()
            .map(|(_, b)| b.origin.x + b.size.width)
            .fold(0.0, f64::max);
        let modes = others
            .iter()
            .filter_map(|id| Some((*id, self.system.current_mode(*id)?)))
            .collect();
        let origin = existing_id.map_or(CGPoint::new(right_edge, 0.0), |id| {
            self.system.bounds(id).origin
        });
        let monitor = existing.map_or_else(|| self.system.connect_virtual(), Ok)?;
        let spec = configure_virtual(spec, |spec| monitor.configure(spec))?;
        let positions = bounds.into_iter().map(|(id, b)| (id, b.origin)).collect();
        self.system.extend(monitor.id(), origin, &positions)?;
        Ok(VirtualChange {
            _configuring: configuring,
            monitor,
            spec,
            origin,
            positions,
            modes,
        })
    }

    fn finish_virtual(&self, change: &VirtualChange) -> Result<()> {
        self.keep_extended(change)?;
        self.put_back_modes(&change.modes);
        self.state.lock().monitor = Some(change.monitor.clone());
        Ok(())
    }

    /// Switches the virtual display to the mode it was configured with, once that is published.
    fn activate_virtual(&self, change: &VirtualChange) -> Result<()> {
        let id = change.monitor.id();
        for attempt in 0..ACTIVATE_ATTEMPTS {
            if attempt > 0 {
                self.system.sleep(ACTIVATE_RETRY);
                self.on_main(|displays| displays.keep_extended(change))?;
            }
            let mode = self.wait_until_published(&change.spec, id)?;
            let active = self.on_main(|displays| {
                if attempt == 0 {
                    displays.keep_extended(change)?;
                }
                let current = displays.current_mode(id).map(|current| current.id);
                Ok::<_, PlatformError>(
                    current == Some(mode.mode.id) || displays.system.set_mode_for_app(id, &mode),
                )
            })?;
            if active {
                return Ok(());
            }
        }
        Err(activation_error())
    }

    /// macOS may start mirroring a display it has just seen; undo that.
    fn keep_extended(&self, change: &VirtualChange) -> Result<()> {
        let id = change.monitor.id();
        if self.system.is_in_mirror_set(id) {
            self.system.extend(id, change.origin, &change.positions)?;
        }
        Ok(())
    }

    fn put_back_modes(&self, saved: &HashMap<DisplayId, OfferedMode>) {
        for (id, saved) in saved {
            if self
                .current_mode(*id)
                .is_some_and(|current| current.id != saved.mode.id)
            {
                self.system.set_mode_for_app(*id, saved);
            }
        }
    }

    fn wait_until_published(&self, spec: &VirtualSpec, id: DisplayId) -> Result<OfferedMode> {
        if let Some(mode) = published(&self.system.modes(id), spec, true) {
            return Ok(mode);
        }
        for _ in 0..PUBLISH_TIMEOUT.as_millis() / PUBLISH_POLL.as_millis() {
            self.system.sleep(PUBLISH_POLL);
            if let Some(mode) = published(&self.system.modes(id), spec, true) {
                return Ok(mode);
            }
        }
        let offered = self.system.modes(id);
        published(&offered, spec, false).ok_or_else(|| {
            let listed: Vec<_> = offered
                .iter()
                .map(|o| format!("{}×{}@{}", o.mode.width, o.mode.height, o.mode.pixel_width))
                .collect();
            PlatformError::internal(format!(
                "macOS did not publish {} × {} at {}×. Available modes: {}.",
                spec.width,
                spec.height,
                scale_factor(spec.hi_dpi),
                listed.join(", ")
            ))
        })
    }

    /// Loads this part of the settings file. Unlike other readers, reports a damaged file.
    fn load_settings(&self) -> Result<Option<VirtualSpec>> {
        self.state.lock().loaded = true;
        let data = match std::fs::read(self.store.path()) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let settings = DisplaySettings::from_object(&json::decode(&data)?);
        let saved = settings.virtual_display;
        self.state.lock().settings = settings;
        Ok(saved)
    }

    // --- Modes ---

    /// The change that makes the virtual display fit, and its mode before that.
    fn plan_virtual_match(
        &self,
        id: DisplayId,
        size: DisplaySize,
    ) -> Result<Option<(VirtualSpec, DisplayMode)>> {
        let logical = validated_size(size.width, size.height, size.hi_dpi)?;
        let current = self.current_mode(id).ok_or_else(unavailable)?;
        let current_rate = virtual_rate(Some(current.refresh_rate));
        let rate = size
            .refresh_rate
            .map_or(current_rate, |rate| virtual_rate(Some(rate)));
        let spec = VirtualSpec::new(logical, size.hi_dpi, Some(rate));
        let fits = spec.has_size_of(&current) && (current_rate - rate).abs() < 0.1;
        Ok((!fits).then_some((spec, current)))
    }

    fn match_physical(&self, id: DisplayId, size: DisplaySize) -> Result<()> {
        let key = self.stable_id(id);
        let current = self.system.current_mode(id).ok_or_else(unavailable)?;
        let offered = self.system.modes(id);
        let swap = current.mode.is_rotated_in(self.system.bounds(id).size);
        let target = choose(
            &current,
            &offered,
            swap,
            (size.width, size.height),
            size.hi_dpi,
        )
        .ok_or_else(|| PlatformError::new("Unsupported display mode", 422))?;
        if target.mode.id == current.mode.id {
            return Ok(());
        }
        // The change outlives this process, so the way back must be on disk before it is made.
        self.change_settings(|settings| {
            settings.record_change(&key, current.mode, Some(target.mode))
        })?;
        self.system.set_mode(id, target)
    }

    fn undo_for(&self, id: DisplayId, key: &str, only_if_unchanged: bool) -> Result<Undo> {
        let current = self.current_mode(id).ok_or_else(unavailable)?;
        let settings = self.settings();
        let Some(original) = settings.original(key) else {
            return Ok(Undo::Nothing);
        };
        let changed_since = settings
            .applied(key)
            .is_some_and(|applied| !applied.matches(&current));
        if (only_if_unchanged && changed_since) || original.matches(&current) {
            Ok(Undo::Forget)
        } else {
            Ok(Undo::SwitchTo(*original))
        }
    }

    fn restore_physical(&self, id: DisplayId, only_if_unchanged: bool) -> Result<()> {
        let key = self.stable_id(id);
        match self.undo_for(id, &key, only_if_unchanged)? {
            Undo::Nothing => return Ok(()),
            Undo::Forget => {}
            Undo::SwitchTo(original) => {
                let offered = self.system.modes(id);
                let target = find_saved(&original, &offered).ok_or_else(|| {
                    PlatformError::new("This display no longer offers its original mode.", 422)
                })?;
                self.system.set_mode(id, target)?;
            }
        }
        self.change_settings(|settings| settings.forget_change(&key))
    }

    fn plan_virtual_restore(
        &self,
        id: DisplayId,
        only_if_unchanged: bool,
    ) -> Result<Option<(VirtualSpec, ())>> {
        match self.undo_for(id, VIRTUAL_KEY, only_if_unchanged)? {
            Undo::Nothing => Ok(None),
            Undo::Forget => {
                self.change_settings(|settings| settings.forget_change(VIRTUAL_KEY))?;
                Ok(None)
            }
            Undo::SwitchTo(original) => {
                let hi_dpi = original.pixel_width > original.width;
                let size = (original.width, original.height);
                let spec = VirtualSpec::new(size, hi_dpi, Some(original.refresh_rate));
                Ok(Some((spec, ())))
            }
        }
    }

    /// Makes `applied` the virtual display to come back with, and its size the one to keep.
    fn save_virtual(&self, applied: VirtualSpec) -> Result<()> {
        self.change_settings(|settings| {
            settings.virtual_display = Some(applied);
            settings.forget_change(VIRTUAL_KEY);
        })
    }

    /// Skips displays that are gone or that someone has changed since.
    fn restore_physical_modes(&self) {
        let originals = self.settings().original_modes.unwrap_or_default();
        for key in originals.keys().filter(|key| *key != VIRTUAL_KEY) {
            if let Some(id) = self.resolve(key)
                && let Err(error) = self.restore_physical(id, true)
            {
                log::warn!("could not restore the mode of {key}: {error}");
            }
        }
    }
}

impl DisplayHost for MacDisplays {
    fn list(&self) -> Vec<Value> {
        let screens = self.system.screens();
        self.enumerated()
            .into_iter()
            .filter_map(|id| self.row_named(id, &screens))
            .collect()
    }

    fn row(&self, id: DisplayId) -> Option<Value> {
        self.row_named(id, &self.system.screens())
    }

    /// Also accepts `main`.
    fn resolve(&self, id: &str) -> Option<DisplayId> {
        match id {
            "main" => {
                let main = self.system.main_display();
                if main == NO_DISPLAY {
                    self.enumerated().first().copied()
                } else {
                    Some(main)
                }
            }
            VIRTUAL_KEY => self.virtual_id(),
            _ => self
                .enumerated()
                .into_iter()
                .find(|display| self.stable_id(*display) == id),
        }
    }

    fn main_display(&self) -> DisplayId {
        self.system.main_display()
    }

    fn validate_virtual_size(&self, width: i64, height: i64, hi_dpi: bool) -> Result<(i64, i64)> {
        validated_size(width, height, hi_dpi)
    }

    fn set_virtual(&self, size: DisplaySize) -> Result<()> {
        let logical = validated_size(size.width, size.height, size.hi_dpi)?;
        let spec = VirtualSpec::new(logical, size.hi_dpi, size.refresh_rate);
        self.change_virtual(
            |_| Ok(Some((spec, ()))),
            |displays, applied, ()| displays.save_virtual(applied),
        )
    }

    fn remove_virtual(&self) -> Result<()> {
        self.on_main(|displays| {
            if displays.state.lock().configuring {
                return Err(change_in_progress());
            }
            displays.change_settings(|settings| {
                settings.virtual_display = None;
                settings.forget_change(VIRTUAL_KEY);
            })?;
            let monitor = displays.state.lock().monitor.take();
            drop(monitor);
            Ok(())
        })
    }

    fn restore_virtual(&self) -> Result<()> {
        self.change_virtual(
            |displays| {
                Ok(displays.load_settings()?.map(|saved| {
                    // A size that cannot be normalized is reported when the change begins.
                    let size = normalized_size(saved.width, saved.height, saved.hi_dpi)
                        .unwrap_or((saved.width, saved.height));
                    let spec = VirtualSpec::new(size, saved.hi_dpi, Some(saved.refresh_rate));
                    (spec, ())
                }))
            },
            |_, _, ()| Ok(()),
        )
    }

    fn match_mode(&self, id: DisplayId, size: DisplaySize) -> Result<()> {
        if size.width <= 0 || size.height <= 0 {
            return Err(PlatformError::new(
                "The display size must be positive.",
                400,
            ));
        }
        self.change_virtual(
            |displays| {
                if Some(id) == displays.virtual_id() {
                    displays.plan_virtual_match(id, size)
                } else {
                    displays.match_physical(id, size).map(|()| None)
                }
            },
            |displays, _, before| {
                let applied = displays.current_mode(id);
                displays.change_settings(|settings| {
                    settings.record_change(VIRTUAL_KEY, before, applied);
                })
            },
        )
    }

    fn restore_mode(&self, id: DisplayId) -> Result<()> {
        self.change_virtual(
            |displays| {
                if Some(id) == displays.virtual_id() {
                    displays.plan_virtual_restore(id, false)
                } else {
                    displays.restore_physical(id, false).map(|()| None)
                }
            },
            |displays, applied, ()| displays.save_virtual(applied),
        )
    }

    fn restore_matched_modes(&self) {
        self.on_main(Self::restore_physical_modes);
        let restored = self.change_virtual(
            |displays| match displays.virtual_id() {
                Some(id) => displays.plan_virtual_restore(id, true),
                None => Ok(None),
            },
            |displays, applied, ()| displays.save_virtual(applied),
        );
        if let Err(error) = restored {
            log::warn!("could not restore the virtual display's mode: {error}");
        }
    }
}
