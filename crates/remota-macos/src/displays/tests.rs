use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use objc2_core_foundation::{CGRect, CGSize};
use serde_json::{Map, json};

use super::mode::tests::{mode, offer};
use super::*;

const LAPTOP: DisplayId = 1;
const DESK: DisplayId = 2;
const VIRTUAL: DisplayId = 9;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "remota-displays-{:016x}",
            u64::from_ne_bytes(bytes)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct FakeDisplay {
    id: DisplayId,
    current: DisplayMode,
    offered: Vec<OfferedMode>,
    bounds: CGRect,
    uuid: Option<String>,
    mirrors: DisplayId,
}

fn rect(x: f64, width: f64, height: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, 0.0), CGSize::new(width, height))
}

fn laptop() -> FakeDisplay {
    let current = mode(1, (1512, 982), 2, 120.0);
    let other = mode(2, (1280, 800), 2, 60.0);
    FakeDisplay {
        id: LAPTOP,
        current,
        offered: vec![offer(current), offer(other)],
        bounds: rect(0.0, 1512.0, 982.0),
        uuid: Some("aaaa".into()),
        mirrors: NO_DISPLAY,
    }
}

fn desk() -> FakeDisplay {
    let current = mode(5, (1920, 1080), 1, 60.0);
    FakeDisplay {
        id: DESK,
        current,
        offered: vec![offer(current)],
        bounds: rect(1512.0, 1920.0, 1080.0),
        uuid: Some("bbbb".into()),
        mirrors: NO_DISPLAY,
    }
}

/// How the fake macOS behaves when a virtual display is set up.
#[derive(Clone, Default)]
struct Behaviour {
    refuse_120: bool,
    refuse_all: bool,
    /// Polls before the new mode shows up.
    publish_after: usize,
    /// Publishes this rate instead of the requested one.
    published_rate: Option<f64>,
    /// `set_mode_for_app` fails this many times.
    failed_switches: usize,
    /// The new display starts out mirroring the laptop.
    starts_mirrored: bool,
    /// Bringing the display up changes the laptop's mode.
    disturbs_laptop: bool,
    /// `set_mode` fails.
    refuse_set_mode: bool,
}

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Machine {
    displays: Vec<FakeDisplay>,
    behaviour: Behaviour,
    configured: Vec<VirtualSpec>,
    pending: Option<(usize, OfferedMode)>,
    connected: usize,
    sleeps: Vec<Duration>,
    /// Run once: at the next sleep, after the virtual display's mode is read, or while its id is.
    on_sleep: Option<Hook>,
    on_mode_read: Option<Hook>,
    on_id_read: Option<Hook>,
    /// Monitors released anywhere but on the main thread.
    released_off_main: usize,
    log: Vec<String>,
}

impl Machine {
    fn display(&mut self, id: DisplayId) -> &mut FakeDisplay {
        self.displays
            .iter_mut()
            .find(|d| d.id == id)
            .expect("known display")
    }
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Machine>>);

struct FakeMonitor(Arc<Mutex<Machine>>);

impl VirtualMonitor for FakeMonitor {
    fn id(&self) -> DisplayId {
        let hook = self.0.lock().on_id_read.take();
        if let Some(hook) = hook {
            hook();
        }
        VIRTUAL
    }

    fn configure(&self, spec: &VirtualSpec) -> bool {
        let mut machine = self.0.lock();
        let behaviour = machine.behaviour.clone();
        if behaviour.refuse_all || (behaviour.refuse_120 && spec.refresh_rate > 60.0) {
            return false;
        }
        machine.configured.push(*spec);
        let id = 100 + machine.configured.len() as i32;
        let rate = behaviour.published_rate.unwrap_or(spec.refresh_rate);
        let new = offer(mode(
            id,
            (spec.width, spec.height),
            scale_factor(spec.hi_dpi),
            rate,
        ));
        machine.pending = Some((behaviour.publish_after, new));
        if behaviour.starts_mirrored {
            machine.display(VIRTUAL).mirrors = LAPTOP;
        }
        if behaviour.disturbs_laptop {
            machine.display(LAPTOP).current = mode(2, (1280, 800), 2, 60.0);
        }
        true
    }
}

impl Drop for FakeMonitor {
    fn drop(&mut self) {
        let mut machine = self.0.lock();
        machine.connected -= 1;
        machine.released_off_main += usize::from(!main_thread::is_current());
        machine.displays.retain(|d| d.id != VIRTUAL);
    }
}

impl DisplaySystem for Fake {
    fn main_display(&self) -> DisplayId {
        LAPTOP
    }
    fn active(&self) -> Vec<DisplayId> {
        self.0.lock().displays.iter().map(|d| d.id).collect()
    }
    fn online(&self) -> Vec<DisplayId> {
        self.active()
    }
    fn screens(&self) -> Vec<(DisplayId, String)> {
        vec![(LAPTOP, "Built-in".into())]
    }
    fn mirror_source(&self, id: DisplayId) -> DisplayId {
        self.0.lock().display(id).mirrors
    }
    fn is_in_mirror_set(&self, id: DisplayId) -> bool {
        self.mirror_source(id) != NO_DISPLAY
    }
    fn uuid(&self, id: DisplayId) -> Option<String> {
        self.0.lock().display(id).uuid.clone()
    }
    fn bounds(&self, id: DisplayId) -> CGRect {
        self.0.lock().display(id).bounds
    }
    fn current_mode(&self, id: DisplayId) -> Option<OfferedMode> {
        let (mode, hook) = {
            let mut machine = self.0.lock();
            let mode = machine.displays.iter().find(|d| d.id == id);
            let mode = mode.map(|d| offer(d.current));
            let hook = (id == VIRTUAL).then(|| machine.on_mode_read.take());
            (mode, hook.flatten())
        };
        if let Some(hook) = hook {
            hook();
        }
        mode
    }
    fn modes(&self, id: DisplayId) -> Vec<OfferedMode> {
        let mut machine = self.0.lock();
        if id == VIRTUAL
            && let Some((polls, new)) = machine.pending.take()
        {
            if polls == 0 {
                machine.display(VIRTUAL).offered = vec![new];
            } else {
                machine.pending = Some((polls - 1, new));
            }
        }
        machine.display(id).offered.clone()
    }
    fn set_mode(&self, id: DisplayId, mode: &OfferedMode) -> Result<()> {
        let mut machine = self.0.lock();
        if machine.behaviour.refuse_set_mode {
            return Err(PlatformError::internal("refused"));
        }
        machine.log.push(format!("set {id} to {}", mode.mode.id));
        machine.display(id).current = mode.mode;
        Ok(())
    }
    fn set_mode_for_app(&self, id: DisplayId, mode: &OfferedMode) -> bool {
        let mut machine = self.0.lock();
        if machine.behaviour.failed_switches > 0 {
            machine.behaviour.failed_switches -= 1;
            return false;
        }
        machine
            .log
            .push(format!("set {id} to {} for app", mode.mode.id));
        machine.display(id).current = mode.mode;
        true
    }
    fn extend(
        &self,
        id: DisplayId,
        origin: CGPoint,
        _: &HashMap<DisplayId, CGPoint>,
    ) -> Result<()> {
        let mut machine = self.0.lock();
        machine.log.push(format!("extend {id} at {}", origin.x));
        // macOS turns mirroring on only after the first arrangement.
        if machine.log.len() > 1 {
            machine.display(id).mirrors = NO_DISPLAY;
        }
        machine.display(id).bounds.origin = origin;
        Ok(())
    }
    fn connect_virtual(&self) -> Result<Arc<dyn VirtualMonitor>> {
        let mut machine = self.0.lock();
        machine.connected += 1;
        machine.displays.push(FakeDisplay {
            id: VIRTUAL,
            current: mode(0, (1, 1), 1, 0.0),
            offered: Vec::new(),
            uuid: None,
            ..desk()
        });
        Ok(Arc::new(FakeMonitor(self.0.clone())))
    }
    fn sleep(&self, duration: Duration) {
        let hook = {
            let mut machine = self.0.lock();
            machine.sleeps.push(duration);
            machine.on_sleep.take()
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

struct Setup {
    displays: MacDisplays,
    fake: Fake,
    store: SettingsStore,
    _dir: TempDir,
}

fn setup_with(behaviour: Behaviour, displays: Vec<FakeDisplay>) -> Setup {
    let dir = TempDir::new();
    let store = SettingsStore::at(dir.0.join("settings.json"));
    let machine = Machine {
        displays,
        behaviour,
        ..Default::default()
    };
    let fake = Fake(Arc::new(Mutex::new(machine)));
    let displays = MacDisplays::with_system(Box::new(fake.clone()), store.clone());
    Setup {
        displays,
        fake,
        store,
        _dir: dir,
    }
}

fn setup(behaviour: Behaviour) -> Setup {
    setup_with(behaviour, vec![laptop(), desk()])
}

fn size(width: i64, height: i64, hi_dpi: bool, refresh_rate: Option<f64>) -> DisplaySize {
    DisplaySize {
        width,
        height,
        hi_dpi,
        refresh_rate,
    }
}

impl Setup {
    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.fake.0.lock().log)
    }
    fn connected(&self) -> usize {
        self.fake.0.lock().connected
    }
    fn saved(&self) -> Map<String, Value> {
        self.store.read()
    }
    fn current(&self, id: DisplayId) -> DisplayMode {
        self.fake.0.lock().display(id).current
    }
    /// Another app, or the user, picks a mode.
    fn change_behind_our_back(&self, id: DisplayId, mode: DisplayMode) {
        self.fake.0.lock().display(id).current = mode;
    }
}

// --- The real display list, read only ---

/// Ports `testLiveCoreGraphicsDisplayEnumerationAndStableIDFallback`.
#[test]
fn live_display_list_and_stable_id_fallback() {
    let dir = TempDir::new();
    let displays = MacDisplays::new(SettingsStore::at(dir.0.join("settings.json")));
    let rows = displays.list();
    assert!(!rows.is_empty());
    assert_eq!(displays.resolve("main"), Some(displays.main_display()));
    assert_eq!(rows[0]["primary"], true);

    for row in &rows {
        let id = row["id"].as_str().unwrap();
        assert!(!id.is_empty());
        assert!(!row["name"].as_str().unwrap().is_empty());
        for side in ["width", "height", "pixelWidth", "pixelHeight"] {
            assert!(row[side].as_i64().unwrap() > 0, "{side}");
        }
        assert!(displays.resolve(id).is_some());
        let modes = row["modes"].as_array().unwrap();
        let [width, height] = [&modes[0][0], &modes[0][1]];
        assert_eq!([width, height], [&row["width"], &row["height"]]);
    }

    let unmapped = 0x7FFF_FFFE;
    let stable = displays.stable_id(unmapped);
    assert!(!stable.is_empty());
    assert_eq!(displays.stable_id(unmapped), stable);
    assert_eq!(displays.resolve(&stable), None);
    assert!(
        !dir.0.join("settings.json").exists(),
        "reading saves nothing"
    );
}

// --- Listing ---

#[test]
fn rows_describe_physical_displays() {
    let s = setup(Behaviour::default());
    let rows = s.displays.list();
    assert_eq!(
        rows,
        [
            json!({
                "id": "aaaa", "name": "Built-in", "width": 1512, "height": 982,
                "pixelWidth": 3024, "pixelHeight": 1964, "refreshRate": 120.0,
                "primary": true, "isVirtual": false, "canRestore": false,
                "modes": [[1512, 982, 2], [1280, 800, 2]],
            }),
            json!({
                "id": "bbbb", "name": "Display", "width": 1920, "height": 1080,
                "pixelWidth": 1920, "pixelHeight": 1080, "refreshRate": 60.0,
                "primary": false, "isVirtual": false, "canRestore": false,
                "modes": [[1920, 1080, 1]],
            }),
        ]
    );
    assert_eq!(s.displays.row(DESK).as_ref(), Some(&rows[1]));
    assert_eq!(s.displays.row(77), None);
}

#[test]
fn a_rotated_display_reports_what_the_user_sees() {
    let rotated = FakeDisplay {
        bounds: rect(1512.0, 1080.0, 1920.0),
        ..desk()
    };
    let s = setup_with(Behaviour::default(), vec![laptop(), rotated]);
    let row = s.displays.row(DESK).unwrap();
    assert_eq!(
        (&row["width"], &row["height"]),
        (&json!(1080), &json!(1920))
    );
    assert_eq!(row["modes"], json!([[1080, 1920, 1]]));
}

#[test]
fn the_main_display_comes_first_and_mirrors_are_hidden() {
    let third = FakeDisplay {
        id: 3,
        uuid: Some(NIL_UUID.into()),
        ..desk()
    };
    let mirror = FakeDisplay {
        id: 4,
        mirrors: LAPTOP,
        ..desk()
    };
    let s = setup_with(Behaviour::default(), vec![desk(), third, laptop(), mirror]);
    assert_eq!(s.displays.enumerated(), [LAPTOP, DESK, 3]);
    assert_eq!(s.displays.stable_id(3), "display-3");
    assert_eq!(s.displays.resolve("bbbb"), Some(DESK));
    assert_eq!(s.displays.resolve("display-3"), Some(3));
    assert_eq!(s.displays.resolve("virtual"), None);
    assert_eq!(s.displays.resolve("cccc"), None);
}

#[test]
fn app_kit_screens_stand_in_for_an_empty_display_list() {
    let s = setup_with(Behaviour::default(), Vec::new());
    assert_eq!(s.displays.enumerated(), [LAPTOP]);
}

// --- Virtual display ---

#[test]
fn a_virtual_display_is_placed_on_the_right_and_saved() {
    let s = setup(Behaviour::default());
    s.displays.set_virtual(size(390, 844, true, None)).unwrap();
    assert_eq!(s.log(), ["extend 9 at 3432", "set 9 to 101 for app"]);
    assert_eq!(
        s.saved()["virtualDisplay"],
        json!({"width": 640, "height": 1386, "hiDPI": true})
    );
    assert_eq!(s.displays.resolve("virtual"), Some(VIRTUAL));
    let row = s.displays.row(VIRTUAL).unwrap();
    assert_eq!(
        (&row["id"], &row["name"]),
        (&json!("virtual"), &json!("Remota Display"))
    );
    assert_eq!((&row["isVirtual"], row.get("modes")), (&json!(true), None));

    // Changing it keeps the monitor and its place.
    s.displays
        .set_virtual(size(1440, 900, true, Some(90.0)))
        .unwrap();
    assert_eq!(s.log(), ["extend 9 at 3432", "set 9 to 102 for app"]);
    assert_eq!(s.saved()["virtualDisplay"]["refreshRate"], 120.0);
    assert_eq!(s.connected(), 1);

    s.displays.remove_virtual().unwrap();
    assert_eq!((s.connected(), s.displays.resolve("virtual")), (0, None));
    assert!(!s.saved().contains_key("virtualDisplay"));
}

#[test]
fn a_refused_refresh_rate_falls_back_to_60() {
    let s = setup(Behaviour {
        refuse_120: true,
        ..Default::default()
    });
    s.displays
        .set_virtual(size(1440, 900, false, Some(120.0)))
        .unwrap();
    assert_eq!(
        s.fake.0.lock().configured,
        [VirtualSpec::new((1440, 900), false, None)]
    );
    assert_eq!(
        s.saved()["virtualDisplay"],
        json!({"width": 1440, "height": 900, "hiDPI": false})
    );
}

#[test]
fn a_refused_virtual_display_leaves_nothing_behind() {
    let s = setup(Behaviour {
        refuse_all: true,
        ..Default::default()
    });
    for _ in 0..2 {
        let error = s
            .displays
            .set_virtual(size(1440, 900, false, None))
            .unwrap_err();
        assert_eq!(error, activation_error());
    }
    assert_eq!((s.connected(), s.displays.resolve("virtual")), (0, None));
    assert!(s.saved().is_empty());
}

#[test]
fn bad_sizes_never_reach_macos() {
    let s = setup(Behaviour::default());
    assert_eq!(
        s.displays
            .set_virtual(size(5000, 900, true, None))
            .unwrap_err()
            .status,
        400
    );
    assert_eq!(
        s.displays.validate_virtual_size(5000, 900, false).unwrap(),
        (5000, 900)
    );
    assert!(s.log().is_empty());
}

#[test]
fn a_mode_published_late_is_waited_for() {
    let s = setup(Behaviour {
        publish_after: 10,
        ..Default::default()
    });
    s.displays
        .set_virtual(size(1440, 900, false, None))
        .unwrap();
    assert_eq!(s.fake.0.lock().sleeps, [PUBLISH_POLL; 10]);
}

#[test]
fn a_mode_never_published_is_an_error() {
    let s = setup(Behaviour {
        publish_after: usize::MAX,
        ..Default::default()
    });
    let error = s
        .displays
        .set_virtual(size(1440, 900, true, None))
        .unwrap_err();
    assert_eq!(
        error.message,
        "macOS did not publish 1440 × 900 at 2×. Available modes: ."
    );
    let waited: Duration = s.fake.0.lock().sleeps.iter().sum();
    assert_eq!((waited, s.connected()), (PUBLISH_TIMEOUT, 0));
    assert_eq!(s.fake.0.lock().released_off_main, 0);
}

#[test]
fn a_mode_at_another_rate_is_accepted_after_the_wait() {
    let s = setup(Behaviour {
        published_rate: Some(75.0),
        ..Default::default()
    });
    s.displays
        .set_virtual(size(1440, 900, false, None))
        .unwrap();
    assert_eq!(s.current(VIRTUAL).refresh_rate, 75.0);
    assert_eq!(s.fake.0.lock().sleeps.len(), 60);
}

#[test]
fn an_unspecified_rate_counts_as_60_but_not_as_120() {
    let offered = [offer(mode(1, (800, 600), 1, 0.0))];
    let spec = |rate| VirtualSpec::new((800, 600), false, Some(rate));
    assert!(published(&offered, &spec(60.0), true).is_some());
    assert!(published(&offered, &spec(120.0), true).is_none());
    assert!(published(&offered, &spec(120.0), false).is_some());

    let offered = [
        offer(mode(1, (800, 600), 1, 75.0)),
        offer(mode(2, (800, 600), 1, 0.0)),
    ];
    let relaxed = |rate| published(&offered, &spec(rate), false).unwrap().mode.id;
    assert_eq!((relaxed(60.0), relaxed(120.0)), (2, 1));
}

#[test]
fn switching_to_the_new_mode_is_retried() {
    let s = setup(Behaviour {
        failed_switches: 4,
        ..Default::default()
    });
    s.displays
        .set_virtual(size(1440, 900, false, None))
        .unwrap();
    assert_eq!(s.fake.0.lock().sleeps, [ACTIVATE_RETRY; 4]);

    let s = setup(Behaviour {
        failed_switches: 5,
        ..Default::default()
    });
    let error = s
        .displays
        .set_virtual(size(1440, 900, false, None))
        .unwrap_err();
    assert_eq!((error, s.connected()), (activation_error(), 0));
}

#[test]
fn mirroring_and_mode_changes_macos_makes_are_undone() {
    let s = setup(Behaviour {
        starts_mirrored: true,
        disturbs_laptop: true,
        ..Default::default()
    });
    s.displays
        .set_virtual(size(1440, 900, false, None))
        .unwrap();
    assert_eq!(
        s.log(),
        [
            "extend 9 at 3432",
            "extend 9 at 3432",
            "set 9 to 101 for app",
            "set 1 to 1 for app"
        ]
    );
}

#[test]
fn only_one_virtual_display_change_runs_at_a_time() {
    let s = setup(Behaviour {
        publish_after: 1,
        ..Default::default()
    });
    let (paused_tx, paused) = mpsc::channel();
    let (resume, resume_rx) = mpsc::channel::<()>();
    s.fake.0.lock().on_sleep = Some(Box::new(move || {
        paused_tx.send(()).unwrap();
        resume_rx.recv().unwrap();
    }));
    std::thread::scope(|scope| {
        let first = scope.spawn(|| s.displays.set_virtual(size(1440, 900, false, None)));
        paused.recv().unwrap();
        for error in [
            s.displays
                .set_virtual(size(800, 600, false, None))
                .unwrap_err(),
            s.displays.remove_virtual().unwrap_err(),
        ] {
            assert_eq!(
                (error.message.as_str(), error.status),
                ("A virtual display change is in progress.", 409)
            );
        }
        assert_eq!(s.displays.list().len(), 3, "listing still works");
        resume.send(()).unwrap();
        first.join().unwrap().unwrap();
    });
    s.displays.remove_virtual().unwrap();
}

/// Runs `work` while another thread removes the virtual display. `arm` gets a hook that starts the
/// removal and waits for it, but not for long: the removal may have to wait for `work` in turn.
fn remove_during(s: &Setup, arm: impl FnOnce(&mut Machine, Hook), work: impl FnOnce()) {
    let (start, started) = mpsc::channel();
    let (finish, finished) = mpsc::channel();
    let hook = Box::new(move || {
        start.send(()).unwrap();
        let _ = finished.recv_timeout(Duration::from_millis(200));
    });
    arm(&mut s.fake.0.lock(), hook);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            started.recv().unwrap();
            while s.displays.remove_virtual().is_err() {}
            let _ = finish.send(());
        });
        work();
    });
}

#[test]
fn a_virtual_display_removed_during_a_match_does_not_come_back() {
    for restore in [false, true] {
        let s = setup(Behaviour::default());
        s.displays.set_virtual(size(1440, 900, true, None)).unwrap();
        s.displays
            .match_mode(VIRTUAL, size(800, 600, true, None))
            .unwrap();
        remove_during(
            &s,
            |machine, hook| machine.on_mode_read = Some(hook),
            || {
                let _ = if restore {
                    s.displays.restore_mode(VIRTUAL)
                } else {
                    s.displays.match_mode(VIRTUAL, size(1024, 768, true, None))
                };
            },
        );
        assert_eq!((s.connected(), s.displays.resolve("virtual")), (0, None));
        assert!(!s.saved().contains_key("virtualDisplay"));
        assert_eq!(s.saved()["originalModes"], json!({}));
    }
}

#[test]
fn a_virtual_display_removed_right_after_it_came_up_is_not_saved() {
    for _ in 0..50 {
        let s = setup(Behaviour {
            publish_after: 1,
            ..Default::default()
        });
        let (start, started) = mpsc::channel();
        s.fake.0.lock().on_sleep = Some(Box::new(move || start.send(()).unwrap()));
        std::thread::scope(|scope| {
            let displays = &s.displays;
            scope.spawn(move || {
                started.recv().unwrap();
                while displays.remove_virtual().is_err() {}
            });
            s.displays.set_virtual(size(1440, 900, true, None)).unwrap();
        });
        assert_eq!(s.connected(), 0);
        assert!(!s.saved().contains_key("virtualDisplay"));
    }
}

#[test]
fn monitors_are_released_on_the_main_thread() {
    let s = setup(Behaviour::default());
    s.displays.set_virtual(size(1440, 900, true, None)).unwrap();
    remove_during(
        &s,
        |machine, hook| machine.on_id_read = Some(hook),
        || {
            s.displays.resolve("virtual");
        },
    );
    assert_eq!(s.connected(), 0);
    assert_eq!(s.fake.0.lock().released_off_main, 0);
}

#[test]
fn a_change_before_the_saved_settings_are_loaded_keeps_them() {
    let s = setup(Behaviour::default());
    let original = mode(7, (1920, 1200), 1, 60.0).to_value();
    let saved = json!({
        "virtualDisplay": {"width": 1440, "height": 900, "hiDPI": true},
        "originalModes": {"aaaa": original, "cccc": original},
        "appliedModes": {"cccc": original},
    });
    fs::write(s.store.path(), saved.to_string()).unwrap();
    s.displays
        .match_mode(LAPTOP, size(1280, 800, true, None))
        .unwrap();
    assert_eq!(s.saved()["virtualDisplay"], saved["virtualDisplay"]);
    assert_eq!(s.saved()["originalModes"], saved["originalModes"]);
    assert_eq!(s.saved()["appliedModes"]["cccc"], original);
    assert_eq!(s.saved()["appliedModes"]["aaaa"]["id"], 2);
}

#[test]
fn the_saved_virtual_display_comes_back() {
    let s = setup(Behaviour::default());
    s.displays.restore_virtual().unwrap();
    assert!(s.log().is_empty(), "nothing saved yet");
    assert!(!s.store.path().exists());

    let saved =
        json!({"virtualDisplay": {"width": 320, "height": 300, "hiDPI": true, "refreshRate": 120}});
    fs::write(s.store.path(), saved.to_string()).unwrap();
    s.displays.restore_virtual().unwrap();
    assert_eq!(
        s.fake.0.lock().configured,
        [VirtualSpec::new((640, 600), true, Some(120.0))]
    );
    assert_eq!(
        Value::Object(s.saved()),
        saved,
        "restoring does not rewrite the file"
    );
}

#[test]
fn damaged_or_impossible_saved_settings_are_reported() {
    let s = setup(Behaviour::default());
    fs::write(s.store.path(), "not json").unwrap();
    assert_eq!(
        s.displays.restore_virtual().unwrap_err().message,
        "Invalid JSON object."
    );

    let saved = json!({"virtualDisplay": {"width": 9000, "height": 900, "hiDPI": false}});
    fs::write(s.store.path(), saved.to_string()).unwrap();
    let error = s.displays.restore_virtual().unwrap_err();
    assert_eq!(
        error.message,
        "Display dimensions must be between 1 and 8192 pixels per side."
    );
    assert_eq!((error.status, s.connected()), (500, 0));
}

// --- Matching and restoring modes ---

#[test]
fn a_matched_physical_mode_is_recorded_then_put_back() {
    let s = setup(Behaviour::default());
    s.displays
        .match_mode(LAPTOP, size(1512, 982, true, None))
        .unwrap();
    assert!(s.log().is_empty() && s.saved().is_empty(), "already there");

    s.displays
        .match_mode(LAPTOP, size(1280, 800, true, Some(60.0)))
        .unwrap();
    assert_eq!(s.log(), ["set 1 to 2"]);
    assert_eq!(s.saved()["originalModes"]["aaaa"]["id"], 1);
    assert_eq!(s.saved()["appliedModes"]["aaaa"]["id"], 2);
    assert_eq!(s.displays.row(LAPTOP).unwrap()["canRestore"], true);

    s.displays.restore_mode(LAPTOP).unwrap();
    assert_eq!(s.log(), ["set 1 to 1"]);
    assert_eq!(s.saved()["originalModes"], json!({}));
    assert_eq!(s.displays.row(LAPTOP).unwrap()["canRestore"], false);
    s.displays.restore_mode(LAPTOP).unwrap();
    assert!(s.log().is_empty(), "nothing left to restore");
}

#[test]
fn match_errors() {
    let s = setup(Behaviour::default());
    let fails = |id, size| {
        let error = s.displays.match_mode(id, size).unwrap_err();
        (error.message, error.status)
    };
    assert_eq!(
        fails(LAPTOP, size(0, 800, true, None)),
        ("The display size must be positive.".into(), 400)
    );
    assert_eq!(
        fails(LAPTOP, size(1281, 800, true, None)),
        ("Unsupported display mode".into(), 422)
    );
    assert_eq!(
        fails(77, size(1280, 800, true, None)),
        ("This display is unavailable.".into(), 404)
    );
    assert_eq!(s.displays.restore_mode(77).unwrap_err().status, 404);
}

#[test]
fn the_way_back_is_saved_before_the_mode_changes() {
    let s = setup(Behaviour {
        refuse_set_mode: true,
        ..Default::default()
    });
    assert_eq!(
        s.displays
            .match_mode(LAPTOP, size(1280, 800, true, None))
            .unwrap_err()
            .message,
        "refused"
    );
    assert_eq!(s.saved()["originalModes"]["aaaa"]["id"], 1);
}

#[test]
fn a_mode_is_not_changed_when_the_way_back_cannot_be_saved() {
    let mut s = setup(Behaviour::default());
    // A file where the settings folder should be.
    fs::write(s._dir.0.join("blocked"), "").unwrap();
    s.displays.store = SettingsStore::at(s._dir.0.join("blocked/settings.json"));
    assert_eq!(
        s.displays
            .match_mode(LAPTOP, size(1280, 800, true, None))
            .unwrap_err()
            .status,
        500
    );
    assert!(s.log().is_empty());
}

#[test]
fn modes_are_put_back_after_a_restart() {
    let s = setup(Behaviour::default());
    s.displays
        .match_mode(LAPTOP, size(1280, 800, true, None))
        .unwrap();
    s.log();
    let restarted = MacDisplays::with_system(Box::new(s.fake.clone()), s.store.clone());
    restarted.restore_virtual().unwrap();
    restarted.restore_matched_modes();
    assert_eq!(s.log(), ["set 1 to 1"]);
    assert_eq!(s.saved()["originalModes"], json!({}));
}

#[test]
fn a_mode_someone_else_picked_since_is_left_alone() {
    let s = setup(Behaviour::default());
    s.displays
        .match_mode(LAPTOP, size(1280, 800, true, None))
        .unwrap();
    s.log();
    s.change_behind_our_back(LAPTOP, mode(3, (1024, 768), 2, 60.0));
    s.displays.restore_matched_modes();
    assert!(s.log().is_empty());
    assert_eq!(
        (&s.saved()["originalModes"], &s.saved()["appliedModes"]),
        (&json!({}), &json!({}))
    );
}

#[test]
fn a_missing_original_mode_is_kept_on_record() {
    let s = setup(Behaviour::default());
    s.displays
        .match_mode(LAPTOP, size(1280, 800, true, None))
        .unwrap();
    s.fake.0.lock().display(LAPTOP).offered.remove(0);
    let error = s.displays.restore_mode(LAPTOP).unwrap_err();
    assert_eq!(
        (error.message.as_str(), error.status),
        ("This display no longer offers its original mode.", 422)
    );
    s.displays.restore_matched_modes();
    assert_eq!(s.saved()["originalModes"]["aaaa"]["id"], 1);
}

#[test]
fn a_matched_virtual_display_goes_back_to_its_saved_size() {
    let s = setup(Behaviour::default());
    s.displays.set_virtual(size(1440, 900, true, None)).unwrap();
    s.displays
        .match_mode(VIRTUAL, size(1440, 900, true, None))
        .unwrap();
    assert_eq!(s.fake.0.lock().configured.len(), 1, "already that size");

    s.displays
        .match_mode(VIRTUAL, size(800, 600, false, Some(120.0)))
        .unwrap();
    assert_eq!(
        s.saved()["virtualDisplay"]["width"],
        1440,
        "a match is temporary"
    );
    assert_eq!(s.saved()["appliedModes"]["virtual"]["width"], 800);
    assert_eq!(s.displays.row(VIRTUAL).unwrap()["canRestore"], true);

    s.displays.restore_matched_modes();
    let last = s.fake.0.lock().configured.last().copied();
    assert_eq!(last, Some(VirtualSpec::new((1440, 900), true, None)));
    assert_eq!(s.saved()["originalModes"], json!({}));
    assert_eq!(
        s.saved()["virtualDisplay"],
        json!({"width": 1440, "height": 900, "hiDPI": true})
    );
}

#[test]
fn matching_the_virtual_display_keeps_its_rate_unless_asked() {
    let s = setup(Behaviour::default());
    s.displays
        .set_virtual(size(1440, 900, true, Some(120.0)))
        .unwrap();
    s.displays
        .match_mode(VIRTUAL, size(1280, 800, true, None))
        .unwrap();
    assert_eq!(s.current(VIRTUAL).refresh_rate, 120.0);
    s.displays
        .match_mode(VIRTUAL, size(1280, 800, true, Some(60.0)))
        .unwrap();
    assert_eq!(s.current(VIRTUAL).refresh_rate, 60.0);
    assert_eq!(
        s.displays
            .match_mode(VIRTUAL, size(9000, 800, false, None))
            .unwrap_err()
            .status,
        400
    );
}

#[test]
fn a_failed_step_does_not_block_the_next_change() {
    let s = setup(Behaviour {
        refuse_all: true,
        ..Default::default()
    });
    let failed = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            failed.store(
                s.displays.set_virtual(size(800, 600, false, None)).is_err(),
                Ordering::SeqCst,
            )
        });
    });
    assert!(failed.load(Ordering::SeqCst));
    s.fake.0.lock().behaviour.refuse_all = false;
    s.displays.set_virtual(size(800, 600, false, None)).unwrap();
}
