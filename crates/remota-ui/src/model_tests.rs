use std::collections::VecDeque;

use super::*;
use crate::support::{FakeHost, peer, ready_mac};
use crate::{TailnetStatus, UpdaterState};

#[derive(Default)]
struct FakeShell {
    now: Mutex<Duration>,
    jobs: Mutex<VecDeque<Job>>,
    timers: Mutex<Vec<(Duration, Job)>>,
    reports: Mutex<Vec<ErrorReport>>,
}

impl Shell for FakeShell {
    fn post(&self, job: Job) {
        self.jobs.lock().push_back(job);
    }
    fn post_after(&self, delay: Duration, job: Job) {
        let due = *self.now.lock() + delay;
        self.timers.lock().push((due, job));
    }
    fn present_error(&self, report: ErrorReport) {
        self.reports.lock().push(report);
    }
}

struct Fixture {
    host: Arc<FakeHost>,
    shell: Arc<FakeShell>,
    model: Arc<HubViewModel>,
    changes: Arc<Mutex<Vec<HubState>>>,
}

impl Fixture {
    fn new(host: FakeHost) -> Self {
        let (host, shell) = (Arc::new(host), Arc::new(FakeShell::default()));
        let model = HubViewModel::new(host.clone(), shell.clone());
        let changes = Arc::new(Mutex::new(Vec::new()));
        let seen = changes.clone();
        model.observe(move |state| seen.lock().push(state));
        host.take_calls();
        Self {
            host,
            shell,
            model,
            changes,
        }
    }

    fn ready() -> Self {
        Self::new(FakeHost::new(ready_mac()))
    }

    /// Connected to Tailscale never, with direct mode off or on.
    fn without_tailscale(direct: bool) -> Self {
        let mut data = ready_mac();
        data.local.direct.enabled = direct;
        data.tailnet = TailnetStatus {
            url: None,
            error: Some("Connect Tailscale to continue.".into()),
        };
        Self::new(FakeHost::new(data))
    }

    fn with_peers(peers: Vec<DesktopPeer>) -> Self {
        let fixture = Self::ready();
        fixture.model.refresh_peers(true, false);
        fixture.answer_discovery(Ok(peers));
        fixture.changes.lock().clear();
        fixture.host.take_calls();
        fixture
    }

    /// Runs what was posted to the main thread, and what that posts in turn.
    fn run(&self) {
        loop {
            let Some(job) = self.shell.jobs.lock().pop_front() else {
                break;
            };
            job();
        }
    }

    fn advance(&self, seconds: f64) {
        *self.shell.now.lock() += Duration::from_secs_f64(seconds);
        let now = *self.shell.now.lock();
        let (due, later) = std::mem::take(&mut *self.shell.timers.lock())
            .into_iter()
            .partition(|(at, _)| *at <= now);
        *self.shell.timers.lock() = later;
        let due: Vec<(Duration, Job)> = due;
        due.into_iter().for_each(|(_, job)| job());
        self.run();
    }

    fn answer_sync(&self) {
        let done = self.host.data().syncs.remove(0);
        done(());
        self.run();
    }

    fn answer_discovery(&self, result: Result<Vec<DesktopPeer>, String>) {
        let (_, done) = self.host.data().discoveries.remove(0);
        done(result);
        self.run();
    }

    fn answer_direct(&self, result: Result<(), String>) {
        let (_, done) = self.host.data().direct.remove(0);
        done(result);
        self.run();
    }

    fn answer_service(&self, result: Result<(), ServiceError>) {
        let done = self.host.data().services.remove(0);
        done(result);
        self.run();
    }

    fn take_changes(&self) -> Vec<HubState> {
        std::mem::take(&mut self.changes.lock())
    }
}

fn ids(state: &HubState) -> Vec<&str> {
    state.peers.iter().map(|peer| peer.id.as_str()).collect()
}

fn sleeping(id: &str) -> DesktopPeer {
    DesktopPeer {
        available: false,
        lan: vec![Default::default()],
        ..peer(id, id)
    }
}

#[test]
fn starts_with_what_the_host_reports() {
    let mut data = ready_mac();
    data.tab = ShareTab::Direct;
    data.local.remote_unlock = ServiceStatus::RequiresApproval;
    let state = Fixture::new(FakeHost::new(data)).model.state();
    assert_eq!(state.device_name, "Amy’s MacBook Pro");
    assert_eq!(
        state.remote_url.as_deref(),
        Some("https://amys-macbook-pro.tail1234.ts.net:7443")
    );
    assert_eq!(state.share_tab, ShareTab::Direct);
    assert_eq!(state.selected_direct_address, "192.168.1.10");
    assert!(state.launch_at_login && !state.remote_unlock);
    assert_eq!(state.app_version, "0.1.0");
}

#[test]
fn refresh_reports_many_changes_once_and_none_when_nothing_changed() {
    let f = Fixture::ready();
    f.model.refresh_local();
    assert!(f.take_changes().is_empty());
    {
        let mut data = f.host.data();
        data.local.device_name = "Renamed".into();
        data.local.display_error = Some("No display".into());
        data.local.direct.port = 8000;
    }
    f.model.refresh_local();
    let changes = f.take_changes();
    assert_eq!(changes.len(), 1);
    assert_eq!(
        (changes[0].device_name.as_str(), changes[0].direct.port),
        ("Renamed", 8000)
    );
}

#[test]
fn derived_state_is_read_when_reported() {
    let f = Fixture::with_peers(vec![peer("a", "A"), peer("b", "B")]);
    f.host.data().controlling = ["b".to_owned(), "stranger".to_owned()].into();
    f.host.data().updater = UpdaterState::Verifying;
    f.model.notify();
    let state = f.take_changes().remove(0);
    assert_eq!(state.incoming_peers, ["b".to_owned()].into());
    assert_eq!(state.updater, UpdaterState::Verifying);
}

#[test]
fn first_viewer_triggers_an_update_check() {
    let f = Fixture::ready();
    for (connections, checks) in [(0, 0), (1, 1), (2, 0), (0, 0), (3, 1)] {
        f.host.data().local.connections = connections;
        f.model.refresh_local();
        assert_eq!(f.host.take_calls().len(), checks, "{connections}");
    }
}

#[test]
fn selected_address_survives_until_its_interface_disappears() {
    let f = Fixture::ready();
    f.model.select_direct_address("10.0.0.5".into());
    f.model.refresh_local();
    assert_eq!(f.model.state().selected_direct_address, "10.0.0.5");
    f.host.data().local.direct_interfaces.remove(1);
    f.model.refresh_local();
    assert_eq!(f.model.state().selected_direct_address, "192.168.1.10");
    f.host.data().local.direct_interfaces.clear();
    f.model.refresh_local();
    assert_eq!(f.model.state().selected_direct_address, "");
}

#[test]
fn tab_choice_is_remembered() {
    let f = Fixture::ready();
    f.model.select_tab(ShareTab::Direct);
    f.model.select_tab(ShareTab::Direct);
    assert_eq!(f.host.take_calls(), ["tab Direct", "tab Direct"]);
    assert_eq!(f.take_changes().len(), 1);
}

#[test]
fn asking_for_a_permission_reads_the_status_again() {
    let f = Fixture::ready();
    f.host.data().local.accessibility = false;
    f.model.request_permission(Permission::ScreenRecording);
    assert_eq!(f.host.take_calls(), ["permission ScreenRecording"]);
    assert!(!f.model.state().accessibility);
}

// --- Copy feedback ---

#[test]
fn copied_feedback_restarts_with_every_copy() {
    let f = Fixture::ready();
    f.model.copy_url();
    f.advance(1.0);
    f.model.copy_url();
    f.advance(1.0);
    assert!(
        f.model.state().copied,
        "the first timer must not end the second feedback"
    );
    f.advance(0.6);
    assert!(!f.model.state().copied);
    let copy = "copy https://amys-macbook-pro.tail1234.ts.net:7443";
    assert_eq!(f.host.take_calls(), [copy, copy]);
}

#[test]
fn each_copy_button_has_its_own_feedback() {
    let f = Fixture::with_peers(vec![peer("a", "A"), peer("b", "B")]);
    f.model.copy_url();
    f.model.copy_direct_url();
    f.model.copy_peer_url(&peer("a", "A"));
    f.model.copy_peer_url(&DesktopPeer {
        url: None,
        ..peer("b", "B")
    });
    let state = f.model.state();
    assert!(state.copied && state.direct_copied);
    assert_eq!(state.copied_peer.as_deref(), Some("a"));
    assert_eq!(
        f.host.take_calls()[1],
        "copy http://192.168.1.10:7444/t/A10B2C"
    );
    f.advance(1.5);
    let state = f.model.state();
    assert!(state.copied && state.direct_copied && state.copied_peer.is_none());
    f.advance(0.1);
    let state = f.model.state();
    assert!(!state.copied && !state.direct_copied);
}

#[test]
fn nothing_is_copied_without_a_link() {
    let f = Fixture::without_tailscale(false);
    f.model.copy_url();
    f.model.copy_direct_url();
    assert!(f.host.take_calls().is_empty() && f.take_changes().is_empty());
}

#[test]
fn ai_text_describes_the_failing_part() {
    let f = Fixture::ready();
    for target in [
        AiCopyTarget::Tailscale,
        AiCopyTarget::Direct,
        AiCopyTarget::Discovery,
    ] {
        f.model.copy_for_ai(target);
    }
    assert!(f.host.take_calls().is_empty(), "nothing failed yet");

    f.host.data().tailnet = TailnetStatus {
        url: None,
        error: Some("exit code 127".into()),
    };
    f.host.data().local.direct_error = Some("bind /?token=secret".into());
    f.model.refresh_local();
    f.model.refresh_peers(true, false);
    f.host.take_calls();

    f.model.copy_for_ai(AiCopyTarget::Tailscale);
    f.advance(1.9);
    f.model.copy_for_ai(AiCopyTarget::Direct);
    f.advance(1.9);
    assert_eq!(f.model.state().ai_copied, Some(AiCopyTarget::Direct));
    f.advance(0.1);
    assert_eq!(f.model.state().ai_copied, None);
    f.model.copy_for_ai(AiCopyTarget::Discovery);

    let calls = f.host.take_calls();
    for (call, parts) in calls.iter().zip([
        [
            "Tailscale host setup",
            "exit code 127",
            "tailscaleURL=none, directEnabled=true, directPort=7444",
        ],
        [
            "Direct Network (port 7444)",
            "token=<redacted>",
            "enabled=true, port=7444, interfaces=2",
        ],
        [
            "Tailscale peer discovery",
            "exit code 127",
            "tailscaleURL=none, directEnabled=true",
        ],
    ]) {
        assert!(parts.iter().all(|part| call.contains(part)), "{call}");
    }
    assert_eq!(calls.len(), 3);
}

// --- Direct mode ---

#[test]
fn direct_switch_stays_where_the_user_put_it_until_the_change_is_done() {
    let f = Fixture::ready();
    f.model.set_direct_enabled(false);
    f.model.refresh_local();
    assert!(
        !f.model.state().direct.enabled,
        "the host still says it is on"
    );
    f.host.data().local.direct.enabled = false;
    f.answer_direct(Ok(()));
    assert!(!f.model.state().direct.enabled);
    f.host.data().local.direct.enabled = true;
    f.model.refresh_local();
    assert!(
        f.model.state().direct.enabled,
        "no longer in flight, so the host decides"
    );
}

#[test]
fn flipping_the_direct_switch_repeatedly_applies_only_the_last_choice() {
    let f = Fixture::ready();
    for enabled in [false, true, false, true] {
        f.model.set_direct_enabled(enabled);
    }
    assert_eq!(f.host.take_calls(), ["direct Enabled(false)"]);
    f.answer_direct(Ok(()));
    assert_eq!(f.host.take_calls(), ["direct Enabled(true)"]);
    f.answer_direct(Ok(()));
    assert!(f.host.take_calls().is_empty());
    f.model.set_direct_enabled(false);
    assert_eq!(f.host.take_calls(), ["direct Enabled(false)"]);
}

#[test]
fn failed_direct_change_goes_back_to_the_host_state() {
    let f = Fixture::without_tailscale(false);
    f.model.set_direct_enabled(true);
    f.host.data().local.direct_error = Some("Port in use".into());
    f.answer_direct(Err("Port in use".into()));
    let state = f.model.state();
    assert!(!state.direct.enabled);
    assert_eq!(state.direct_error.as_deref(), Some("Port in use"));
}

#[test]
fn port_change_reports_back_after_the_state_is_fresh() {
    let f = Fixture::ready();
    let answer = Arc::new(Mutex::new(Vec::new()));
    for result in [Ok(()), Err("Port in use".to_owned())] {
        let (seen, model) = (answer.clone(), f.model.clone());
        f.model.set_direct_port(9000, move |error| {
            seen.lock().push((error, model.state().direct.port));
        });
        f.host.data().local.direct.port += 1;
        f.answer_direct(result);
    }
    assert_eq!(
        *answer.lock(),
        [(None, 7445), (Some("Port in use".to_owned()), 7446)]
    );
    assert_eq!(
        f.host.take_calls(),
        ["direct Port(9000)", "direct Port(9000)"]
    );
}

#[test]
fn rotating_the_code_shows_the_new_link() {
    let f = Fixture::ready();
    f.model.rotate_direct_token();
    f.host.data().local.direct.token = "Z9Y8X7".into();
    f.answer_direct(Ok(()));
    assert_eq!(f.host.take_calls(), ["direct RotateToken"]);
    assert!(
        f.model
            .state()
            .direct_share_url()
            .unwrap()
            .ends_with("/t/Z9Y8X7")
    );
}

// --- Peer discovery ---

#[test]
fn background_refresh_is_skipped_in_direct_only_mode() {
    let f = Fixture::without_tailscale(true);
    f.model.refresh_peers(false, true);
    assert!(f.host.take_calls().is_empty() && f.take_changes().is_empty());
}

#[test]
fn background_refresh_keeps_the_error_without_flicker() {
    let f = Fixture::without_tailscale(false);
    f.model.refresh_peers(false, false);
    f.answer_sync();
    let error = f.model.state().discovery_error;
    assert_eq!(error.as_deref(), Some("Connect Tailscale to continue."));
    f.host.take_calls();
    f.take_changes();

    f.model.refresh_peers(false, true);
    assert_eq!(f.model.state().discovery_error, error);
    f.answer_sync();
    assert_eq!(
        f.host.take_calls(),
        ["check updates if stale", "sync", "peers"]
    );
    assert!(f.take_changes().is_empty());
}

#[test]
fn manual_refresh_syncs_even_in_direct_only_mode() {
    let f = Fixture::without_tailscale(true);
    f.model.refresh_peers(false, false);
    assert!(f.model.state().discovering);
    f.answer_sync();
    let state = f.model.state();
    assert!(!state.discovering);
    assert_eq!(
        state.discovery_error.as_deref(),
        Some("Connect Tailscale to continue.")
    );
    assert_eq!(
        f.host.take_calls(),
        ["check updates if stale", "sync", "peers"]
    );
}

#[test]
fn only_one_refresh_runs_at_a_time() {
    let f = Fixture::ready();
    f.model.refresh_peers(false, false);
    f.model.refresh_peers(false, false);
    f.answer_sync();
    f.model.refresh_peers(true, false);
    assert_eq!(f.host.data().discoveries.len(), 1);
    f.answer_discovery(Ok(vec![]));
    f.host.take_calls();
    f.model.refresh_peers(true, false);
    assert_eq!(
        f.host.take_calls(),
        ["check updates if stale", "discover with progress"]
    );
}

#[test]
fn partial_results_only_ever_grow_the_list() {
    let f = Fixture::ready();
    f.model.refresh_peers(true, false);
    let partial = f.host.data().discoveries[0].0.clone().unwrap();
    partial(vec![peer("a", "A"), peer("b", "B")]);
    partial(vec![peer("c", "C")]);
    f.run();
    assert_eq!(ids(&f.model.state()), ["a", "b"]);
    assert!(f.model.state().discovering);
    f.answer_discovery(Ok(vec![peer("c", "C")]));
    assert_eq!(ids(&f.model.state()), ["c"]);
    partial(vec![peer("a", "A"), peer("b", "B")]);
    f.run();
    assert_eq!(ids(&f.model.state()), ["c"], "too late");

    f.model.refresh_peers(true, false);
    assert!(
        f.host.data().discoveries[0].0.is_none(),
        "a list on screen is replaced in one go"
    );
}

#[test]
fn failed_discovery_keeps_the_known_peers() {
    let f = Fixture::with_peers(vec![peer("a", "A")]);
    f.model.refresh_peers(true, false);
    f.answer_discovery(Err("tailscale: exit code 1".into()));
    let state = f.model.state();
    assert_eq!(ids(&state), ["a"]);
    assert_eq!(
        state.discovery_error.as_deref(),
        Some("tailscale: exit code 1")
    );
    assert!(!state.discovering);
    f.model.refresh_peers(true, false);
    f.answer_discovery(Ok(vec![]));
    assert_eq!(f.model.state().discovery_error, None);
}

#[test]
fn viewing_changes_during_a_search_beat_what_the_search_saw() {
    let f = Fixture::with_peers(vec![peer("a", "A"), peer("b", "B")]);
    f.model.set_peer_viewing("a", true);
    f.model.refresh_peers(true, false);
    f.model.set_peer_viewing("b", true);
    f.host.take_calls();
    f.answer_discovery(Ok(vec![peer("a", "A"), peer("b", "B")]));
    assert_eq!(
        f.host.take_calls(),
        ["peers a b*"],
        "a was told before the search began"
    );
}

#[test]
fn viewing_change_is_passed_on_once() {
    let f = Fixture::with_peers(vec![peer("a", "A")]);
    f.model.set_peer_viewing("a", true);
    f.model.set_peer_viewing("a", true);
    f.model.set_peer_viewing("unknown", true);
    assert_eq!(f.host.take_calls(), ["peers a*"]);
    assert_eq!(f.take_changes().len(), 1);
}

#[test]
fn viewing_peers_are_asked_again() {
    let viewing = |id| DesktopPeer {
        viewing: true,
        ..peer(id, id)
    };
    let f = Fixture::with_peers(vec![
        viewing("a"),
        viewing("b"),
        viewing("c"),
        peer("idle", "Idle"),
        DesktopPeer {
            available: false,
            ..viewing("gone")
        },
        DesktopPeer {
            url: None,
            ..viewing("no-url")
        },
    ]);
    f.model.refresh_viewing_peers();
    let probes = std::mem::take(&mut f.host.data().probes);
    assert_eq!(probes.len(), 3);
    f.model.set_connecting_peers(vec!["b".into()]);
    for (probe, answer) in probes.into_iter().zip([Some(false), Some(false), None]) {
        probe(answer);
    }
    f.run();
    let state = f.model.state();
    let viewing = state
        .peers
        .iter()
        .filter(|p| p.viewing)
        .map(|p| p.id.as_str());
    assert_eq!(viewing.collect::<Vec<_>>(), ["b", "c", "gone", "no-url"]);
}

#[test]
fn a_peer_being_opened_is_not_opened_twice() {
    let f = Fixture::with_peers(vec![peer("a", "A")]);
    f.model.connect(&peer("a", "A"));
    f.model.set_connecting_peers(vec!["a".into()]);
    f.model.connect(&peer("a", "A"));
    assert_eq!(f.host.take_calls(), ["open a"]);
}

// --- Wake ---

#[test]
fn waking_shows_the_relay_then_looks_again() {
    let f = Fixture::with_peers(vec![sleeping("a"), peer("b", "B")]);
    f.model.wake(&sleeping("a"));
    f.model.wake(&sleeping("a"));
    assert_eq!(f.host.take_calls(), ["wake a"]);
    assert_eq!(f.model.state().waking_peers, ["a"]);
    let (request, done) = f.host.data().wakes.remove(0);
    assert_eq!(
        (request.peers.len(), request.local_name.as_str()),
        (2, "Amy’s MacBook Pro")
    );
    done(Ok(WakeResult {
        via: "Studio".into(),
        ..WakeResult::default()
    }));
    f.run();
    let state = f.model.state();
    assert!(state.waking_peers.is_empty());
    let feedback = &state.wake_feedback["a"];
    assert!(feedback.message.contains("Studio") && !feedback.is_error && feedback.detail.is_none());
    f.advance(3.9);
    assert_eq!(f.model.state().wake_feedback.len(), 1);
    f.advance(0.1);
    assert!(f.model.state().wake_feedback.is_empty());
    assert_eq!(f.host.take_calls(), ["check updates if stale", "sync"]);
}

#[test]
fn failed_wake_explains_itself_and_a_new_try_clears_it() {
    let f = Fixture::with_peers(vec![sleeping("a")]);
    let fail = |error: &str| {
        f.model.wake(&sleeping("a"));
        assert!(f.model.state().wake_feedback.is_empty());
        let (_, done) = f.host.data().wakes.remove(0);
        done(Err(error.into()));
        f.run();
        f.model.state().wake_feedback["a"].clone()
    };
    let no_relay = fail("Not on 10.0.0.0/24 and no online Remota peer on that LAN is available");
    assert_eq!(no_relay.message, lang::t("devices.wakeNoRelay", &[]));
    f.advance(4.0);
    let failed = fail("UDP send failed");
    assert_eq!(failed.message, lang::t("devices.wakeFailed", &[]));
    assert_eq!(
        (failed.is_error, failed.detail.as_deref()),
        (true, Some("UDP send failed"))
    );
    f.advance(4.0);
    assert_eq!(
        f.model.state().wake_feedback.len(),
        1,
        "the first timer was cancelled"
    );
    f.host.take_calls();
    f.advance(1.0);
    assert!(f.model.state().wake_feedback.is_empty());
    assert!(
        f.host.take_calls().is_empty(),
        "nothing to look for after a failure"
    );
}

#[test]
fn awake_or_unreachable_peers_are_not_woken() {
    let f = Fixture::ready();
    f.model.wake(&DesktopPeer {
        available: true,
        ..sleeping("a")
    });
    f.model.wake(&DesktopPeer {
        lan: vec![],
        ..sleeping("a")
    });
    assert!(f.host.take_calls().is_empty());
}

// --- Services ---

fn service_error() -> ServiceError {
    ServiceError {
        domain: "SMAppServiceErrorDomain".into(),
        code: 1,
        message: "Operation not permitted".into(),
    }
}

#[test]
fn service_changes_follow_the_host() {
    let f = Fixture::ready();
    f.model.set_launch_at_login(false);
    f.model.set_remote_unlock(true);
    assert_eq!(f.host.take_calls(), ["login false", "unlock true"]);
    f.host.data().local.launch_at_login = ServiceStatus::NotRegistered;
    f.host.data().local.remote_unlock = ServiceStatus::Enabled;
    f.answer_service(Ok(()));
    f.answer_service(Ok(()));
    let state = f.model.state();
    assert!(!state.launch_at_login && state.remote_unlock);
    assert!(f.shell.reports.lock().is_empty());
}

#[test]
fn service_failures_are_reported_with_the_details() {
    let f = Fixture::ready();
    f.host.data().local.launch_at_login = ServiceStatus::NotRegistered;
    f.model.set_launch_at_login(true);
    f.answer_service(Err(service_error()));
    f.model.set_remote_unlock(false);
    f.answer_service(Err(service_error()));
    let reports = std::mem::take(&mut *f.shell.reports.lock());
    let [login, unlock] = &reports[..] else {
        panic!("{reports:?}")
    };
    assert_eq!(login.tag, "launch-at-login-error");
    assert_eq!(login.title, lang::t("alert.launchAtLoginFailed", &[]));
    assert_eq!(login.summary, lang::t("alert.launchAtLoginSummary", &[]));
    assert_eq!(
        login.raw_error,
        "SMAppServiceErrorDomain (1): Operation not permitted"
    );
    assert_eq!(
        login.status,
        "action=enable, status=notRegistered, inApplications=false"
    );
    assert_eq!(unlock.tag, "remote-unlock-error");
    assert_eq!(
        unlock.status,
        "action=disable, status=notRegistered, inApplications=false, plist=daemon.plist"
    );
    assert!(
        !f.host
            .take_calls()
            .contains(&"login items settings".to_owned())
    );
}

#[test]
fn pending_approval_opens_system_settings() {
    let f = Fixture::ready();
    f.host.data().local.remote_unlock = ServiceStatus::RequiresApproval;
    f.model.set_remote_unlock(false);
    f.answer_service(Ok(()));
    assert!(
        f.shell.reports.lock().is_empty(),
        "turning it off needs no approval"
    );
    f.model.set_remote_unlock(true);
    f.answer_service(Ok(()));
    let report = f.shell.reports.lock().remove(0);
    assert_eq!(
        report.summary,
        lang::t("alert.loginItemRequiresApproval", &[])
    );
    assert!(report.raw_error.contains("requires user approval"));
    assert!(report.status.contains("status=requiresApproval"));
    assert_eq!(
        f.host.take_calls(),
        ["unlock false", "unlock true", "login items settings"]
    );
}

#[test]
fn unknown_service_status_shows_its_number() {
    assert_eq!(ServiceStatus::Unknown(9).to_string(), "unknown(9)");
    assert_eq!(ServiceStatus::NotFound.to_string(), "notFound");
}

#[test]
fn answers_after_the_window_is_gone_are_ignored() {
    let f = Fixture::with_peers(vec![sleeping("a")]);
    f.model.copy_url();
    f.model.wake(&sleeping("a"));
    f.model.refresh_peers(false, false);
    let Fixture {
        host, shell, model, ..
    } = f;
    let weak = Arc::downgrade(&model);
    drop(model);
    assert!(
        weak.upgrade().is_none(),
        "completions must not keep the model alive"
    );
    let (_, done) = host.data().wakes.remove(0);
    done(Err("late".into()));
    let sync = host.data().syncs.remove(0);
    sync(());
    host.take_calls();
    std::mem::take(&mut *shell.jobs.lock())
        .into_iter()
        .for_each(|job| job());
    std::mem::take(&mut *shell.timers.lock())
        .into_iter()
        .for_each(|(_, job)| job());
    assert!(host.take_calls().is_empty());
}

#[test]
fn completions_may_come_from_any_thread() {
    let f = Fixture::ready();
    f.model.refresh_peers(true, false);
    let (partial, done) = f.host.data().discoveries.remove(0);
    std::thread::spawn(move || {
        partial.unwrap()(vec![peer("a", "A")]);
        done(Ok(vec![peer("a", "A"), peer("b", "B")]));
    })
    .join()
    .unwrap();
    assert!(
        f.model.state().peers.is_empty(),
        "nothing happens off the main thread"
    );
    f.run();
    assert_eq!(ids(&f.model.state()), ["a", "b"]);
}
