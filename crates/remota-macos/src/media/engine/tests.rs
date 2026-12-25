use std::sync::Barrier;
use std::sync::atomic::AtomicBool;

use objc2_core_foundation::CFRetained;
use remota_core::control_frame::encode_cursor_shape;
use serde_json::json;

use super::super::testing::{FakeInput, FakeLinks, FakeScreens, FakeStream, eventually, offer};
use super::super::{InputSession, pattern::Painter};
use super::*;

struct Fixture {
    engine: MediaEngine,
    links: FakeLinks,
    screens: Arc<FakeScreens>,
    inputs: Arc<Mutex<Vec<Arc<FakeInput>>>>,
    shape: Arc<Mutex<&'static str>>,
    display_changed: ChangeHandler,
    /// What the app and the system were told, in order.
    told: Arc<Mutex<Vec<String>>>,
    reverse_control: Arc<AtomicBool>,
}

fn fixture() -> Fixture {
    let screens = FakeScreens::new();
    fixture_showing(screens.clone(), screens)
}

fn fixture_showing(source: Arc<dyn ScreenSource>, screens: Arc<FakeScreens>) -> Fixture {
    let links = FakeLinks::default();
    let shape = Arc::new(Mutex::new("default"));
    let told: Arc<Mutex<Vec<String>>> = Arc::default();
    let reverse_control = Arc::new(AtomicBool::new(false));
    let inputs: Arc<Mutex<Vec<Arc<FakeInput>>>> = Arc::default();
    let display_changed: Arc<Mutex<Option<ChangeHandler>>> = Arc::default();

    let refuses = reverse_control.clone();
    let hooks = MediaHooks {
        check_control_direction: Arc::new(move |_, switch| {
            let refused = refuses.load(Ordering::SeqCst) && !switch;
            if refused {
                Err(PlatformError::reverse_control_active())
            } else {
                Ok(())
            }
        }),
        connection_path: Arc::new(|id, last| Some(format!("{id} {}", last.unwrap_or("unknown")))),
    };
    let made = inputs.clone();
    let create_input: InputFactory = Arc::new(move |display| {
        let input = Arc::new(FakeInput::default());
        input.set_display(display);
        made.lock().push(input.clone());
        input
    });
    let (cursor, handler, log) = (shape.clone(), display_changed.clone(), told.clone());
    let parts = Parts {
        create_link: links.factory(),
        screens: source,
        sound: None,
        cursor: Arc::new(move || *cursor.lock()),
        pacer: Arc::default(),
        presence: Box::new(move |on_change| {
            *handler.lock() = Some(on_change);
            Box::new(move |active| log.lock().push(format!("active {active}")))
        }),
    };
    let engine = MediaEngine::with_parts(hooks, create_input, parts);
    let (counts, ends) = (told.clone(), told.clone());
    engine.set_events(MediaEvents {
        on_session_count_changed: Arc::new(move |count| {
            counts.lock().push(format!("count {count}"))
        }),
        on_all_sessions_closed: Arc::new(move || ends.lock().push("all closed".into())),
    });
    let display_changed = display_changed.lock().clone().unwrap();
    Fixture {
        engine,
        links,
        screens,
        inputs,
        shape,
        display_changed,
        told,
        reverse_control,
    }
}

impl Fixture {
    fn join(&self, offer: OfferRequest) -> String {
        self.engine.answer(offer).unwrap().session_id
    }

    /// A session whose viewer is connected and whose stream runs.
    fn join_fully(&self, offer: OfferRequest) -> (String, Arc<FakeStream>) {
        let before = self.screens.stream_count();
        let id = self.join(offer);
        self.links.last().connect();
        eventually("the stream started", || {
            self.screens.stream_count() > before && self.screens.stream().did("start")
        });
        (id, self.screens.stream())
    }

    fn message(&self, data: &[u8]) {
        self.links.last().events.on_datachannel_message(data);
    }

    fn input(&self) -> Arc<FakeInput> {
        self.inputs.lock().last().unwrap().clone()
    }
}

fn viewer(id: &str, ip: &str) -> TailNode {
    TailNode {
        id: id.into(),
        tailscale_ips: Some(vec![ip.into()]),
        relay: Some("fra".into()),
        ..Default::default()
    }
}

fn from_tailnet(id: &str, ip: &str) -> OfferRequest {
    OfferRequest {
        direct: false,
        viewer: Some(viewer(id, ip)),
        owner_client_ip: None,
        ..offer()
    }
}

// Ported from SessionOwnershipTests: the engine's half of the rules the HTTP routes enforce.

#[test]
fn only_the_device_that_started_a_session_may_touch_it() {
    let f = fixture();
    let id = f.join(offer());
    let access = |ip: Option<&str>, direct| f.engine.session_access(&id, ip, direct);
    assert_eq!(access(Some("203.0.113.5"), true), SessionAccess::Allowed);
    assert_eq!(access(Some("203.0.113.9"), true), SessionAccess::Forbidden);
    assert_eq!(access(None, true), SessionAccess::Forbidden);
    assert_eq!(access(Some("203.0.113.5"), false), SessionAccess::Forbidden);
    assert_eq!(
        f.engine
            .session_access("no such id", Some("203.0.113.5"), true),
        SessionAccess::NotFound
    );

    let id = f.join(from_tailnet("n1", "FD7A:115C::1"));
    let access = |ip: Option<&str>, direct| f.engine.session_access(&id, ip, direct);
    assert_eq!(access(Some("fd7a:115c::1"), false), SessionAccess::Allowed);
    assert_eq!(
        access(Some("fd7a:115c::2"), false),
        SessionAccess::Forbidden
    );
    assert_eq!(access(Some("fd7a:115c::1"), true), SessionAccess::Forbidden);
}

#[test]
fn windows_of_one_client_share_the_host_and_a_new_client_takes_over() {
    let f = fixture();
    let from = |client: Option<&str>| OfferRequest {
        client_id: client.map(Into::into),
        ..offer()
    };
    let first = f.join(from(Some("device-a")));
    let second = f.join(from(Some("device-a")));
    assert_eq!(f.engine.session_count(), 2);
    // Clients without an id neither replace anybody nor are safe from it.
    let third = f.join(from(None));
    let fourth = f.join(from(Some("")));
    assert_eq!(f.engine.session_count(), 4);

    let replaced = f.links.0.lock().clone();
    let last = f.join(from(Some("device-b")));
    assert_eq!(f.engine.session_count(), 1);
    for link in &replaced {
        assert!(
            link.calls
                .lock()
                .ends_with(&["text session-replaced".into(), "close".into()])
        );
    }
    for id in [first, second, third, fourth] {
        assert!(f.engine.stats(&id).is_none());
    }
    f.engine.close(&last);
    assert_eq!(f.told.lock().last().unwrap(), "all closed");
}

#[test]
fn of_two_clients_that_join_at_once_one_stays() {
    for round in 0..300 {
        let f = fixture();
        let start = Barrier::new(2);
        let answers = thread::scope(|scope| {
            ["device-a", "device-b"]
                .map(|client| {
                    let (engine, start) = (&f.engine, &start);
                    scope.spawn(move || {
                        let offer = OfferRequest {
                            client_id: Some(client.into()),
                            ..offer()
                        };
                        start.wait();
                        engine.answer(offer)
                    })
                })
                .map(|client| client.join().unwrap())
        });
        assert_eq!(f.engine.session_count(), 1, "round {round}: {answers:?}");
        let stayed = f.engine.inner.all_sessions()[0].id.clone();
        assert!(answers.iter().flatten().any(|a| a.session_id == stayed));
    }
}

#[test]
fn the_app_hears_about_every_change() {
    let f = fixture();
    let id = f.join(offer());
    f.engine.close(&id);
    f.engine.close(&id);
    let expected = [
        "active true",
        "count 1",
        "active false",
        "count 0",
        "all closed",
        "active false",
        "count 0",
    ];
    assert_eq!(f.told.lock()[..], expected);
    assert_eq!(id.len(), 36);
    assert_eq!(id, id.to_uppercase());
}

#[test]
fn an_event_handler_may_call_back() {
    let f = fixture();
    let engine = Arc::new(f.engine);
    let (weak, seen) = (Arc::downgrade(&engine), Arc::new(Mutex::new(Vec::new())));
    let log = seen.clone();
    engine.set_events(MediaEvents {
        on_session_count_changed: Arc::new(move |count| {
            let engine = weak.upgrade().unwrap();
            log.lock().push((count, engine.session_count()));
            engine.end_direct_viewers();
        }),
        on_all_sessions_closed: Arc::new(|| ()),
    });
    let error = engine.answer(offer()).unwrap_err();
    assert_eq!(error.message, "Session closed.");
    assert_eq!(engine.session_count(), 0);
    assert_eq!(seen.lock().last().unwrap(), &(0, 0));
}

#[test]
fn a_refused_offer_leaves_no_session() {
    let f = fixture();
    f.reverse_control.store(true, Ordering::SeqCst);
    let error = f
        .engine
        .answer(from_tailnet("n1", "100.64.0.1"))
        .unwrap_err();
    assert_eq!((error.status, error.code), (409, Some("reverse-control")));
    assert_eq!(f.engine.session_count(), 0);
    assert!(!f.links.last().called("offer offer"));
    assert!(f.links.last().called("close"));
    assert_eq!(f.told.lock().last().unwrap(), "all closed");
    f.join(OfferRequest {
        switch_direction: true,
        ..from_tailnet("n1", "100.64.0.1")
    });

    let error = f
        .engine
        .answer(OfferRequest {
            host_ips: vec![],
            ..offer()
        })
        .unwrap_err();
    assert_eq!(
        error.message,
        "No host IP available for RemotaRTC negotiation."
    );
    assert_eq!(f.engine.session_count(), 1);
}

#[test]
fn viewers_are_found_and_sent_away_by_address() {
    let f = fixture();
    f.join(from_tailnet("n1", "100.64.0.1"));
    let link = f.links.last();
    f.join(offer());
    assert!(f.engine.is_controlled_by("n1") && !f.engine.is_controlled_by("n2"));
    assert!(f.engine.has_viewer(Some("100.64.0.1")));
    assert!(!f.engine.has_viewer(Some("100.64.0.2")) && !f.engine.has_viewer(None));
    f.engine.end_viewers(None);
    f.engine.end_viewers(Some("100.64.0.2"));
    assert_eq!(f.engine.session_count(), 2);
    f.engine.end_viewers(Some("100.64.0.1"));
    assert!(link.called("text direction-switched") && link.called("close"));
    assert_eq!(f.engine.session_count(), 1);
    f.engine.end_direct_viewers();
    assert_eq!(f.engine.session_count(), 0);
}

#[test]
fn input_reaches_the_host_and_nothing_stays_pressed() {
    let f = fixture();
    let (id, _) = f.join_fully(offer());
    let input = f.input();
    f.message(&[1, 2, 3]);
    f.message(&[8]);
    f.message(&[9]);
    f.message(&[0]);
    f.message(b"");
    f.message(b"hello");
    f.message(&[7, 7]);
    eventually("the last message", || input.did("handle [7, 7]"));
    f.engine.close(&id);
    assert_eq!(
        input.0.lock()[..],
        [
            "display 1",
            "handle [1, 2, 3]",
            "handle [8]",
            "handle [7, 7]",
            "release"
        ]
    );
    f.message(&[1]);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(input.0.lock().len(), 5);
}

#[test]
fn a_started_stream_shows_pictures_and_stops_with_its_session() {
    let f = fixture();
    f.engine.set_last_session_error(Some("old".into()));
    let (id, stream) = f.join_fully(OfferRequest {
        show_cursor: true,
        fps: 30,
        ..offer()
    });
    assert!(stream.did("open 1920 1920x1080@30 cursor=true wide=false"));
    eventually("the old error is forgotten", || {
        f.engine.last_session_error().is_none()
    });
    let link = f.links.last();
    stream.send_picture(1000);
    eventually("a frame", || !link.frames.lock().is_empty());
    assert!(link.frames.lock()[0].is_keyframe);
    f.engine.close(&id);
    eventually("the stream stopped", || stream.did("detach"));
    assert_eq!(stream.log.lock()[1..], ["start", "stop", "detach"]);
}

#[test]
fn a_viewer_can_ask_for_a_keyframe() {
    let f = fixture();
    let (_, stream) = f.join_fully(offer());
    let link = f.links.last();
    let keyframes = || {
        link.frames
            .lock()
            .iter()
            .filter(|frame| frame.is_keyframe)
            .count()
    };
    stream.send_picture(1000);
    eventually("the first frame", || keyframes() == 1);
    f.message(b"request-keyframe");
    eventually("another keyframe", || keyframes() == 2);
    link.events.on_request_keyframe();
    eventually("and another", || keyframes() == 3);
}

#[test]
fn a_stream_that_cannot_start_ends_the_session() {
    let f = fixture();
    f.screens.starts_to_fail.store(1, Ordering::SeqCst);
    f.join(offer());
    eventually("the session closed", || f.engine.session_count() == 0);
    assert_eq!(
        f.engine.last_session_error().as_deref(),
        Some("could not start")
    );

    let id = f.join(OfferRequest {
        display: 9,
        ..offer()
    });
    eventually("the session closed", || f.engine.session_count() == 0);
    let error = f.engine.last_session_error();
    assert_eq!(
        error.as_deref(),
        Some("The selected display is no longer available.")
    );
    assert!(
        !f.engine
            .update_stream(
                &id,
                StreamUpdate {
                    fps: Some(30),
                    ..Default::default()
                }
            )
            .unwrap()
    );
}

#[test]
fn a_lost_viewer_ends_the_session() {
    let f = fixture();
    f.join_fully(offer());
    f.links.last().events.on_disconnected();
    eventually("the session closed", || f.engine.session_count() == 0);
    eventually("everybody knows", || {
        f.told.lock().last().unwrap() == "all closed"
    });
}

#[test]
fn an_interrupted_stream_is_replaced() {
    let f = fixture();
    let (_, old) = f.join_fully(offer());
    // Several reasons in a row restart it once.
    old.events.stopped("display unplugged".into());
    (f.display_changed)();
    (f.display_changed)();
    eventually("a new stream", || {
        f.screens.stream_count() == 2 && f.screens.stream().did("start")
    });
    assert_eq!(old.log.lock()[1..], ["start", "stop", "detach"]);
    std::thread::sleep(RESTART_DEBOUNCE * 2);
    assert_eq!(f.screens.stream_count(), 2);
    assert_eq!(f.engine.session_count(), 1);
}

#[test]
fn restarting_is_tried_four_times() {
    let f = fixture();
    f.join_fully(offer());
    f.screens.starts_to_fail.store(3, Ordering::SeqCst);
    (f.display_changed)();
    eventually("the fifth stream", || {
        f.screens.stream_count() == 5 && f.screens.stream().did("start")
    });
    assert_eq!(f.engine.session_count(), 1);
    assert_eq!(f.engine.last_session_error(), None);

    f.screens.displays.lock().clear();
    (f.display_changed)();
    eventually("the session closed", || f.engine.session_count() == 0);
    let error = f.engine.last_session_error();
    assert_eq!(
        error.as_deref(),
        Some("The selected display is no longer available.")
    );
}

#[test]
fn a_restart_nobody_waits_for_does_not_happen() {
    let f = fixture();
    (f.display_changed)();
    let (id, _) = f.join_fully(offer());
    (f.display_changed)();
    f.engine.close(&id);
    f.join_fully(offer());
    std::thread::sleep(RESTART_DEBOUNCE * 2);
    assert_eq!(f.screens.stream_count(), 2);
}

#[test]
fn switching_displays_moves_picture_and_input() {
    let f = fixture();
    let (id, stream) = f.join_fully(offer());
    let update = StreamUpdate {
        max_bitrate_mbps: Some(5),
        update_bitrate: true,
        fps: Some(30),
        show_cursor: None,
    };
    assert!(f.engine.switch_display(&id, 2, update).unwrap());
    assert!(stream.did("config 2560x1440@30 cursor=false wide=true") && stream.did("screen 2560"));
    assert!(f.input().did("display 2"));
    assert!(f.links.last().called("limits 300000 5000000"));

    let error = f
        .engine
        .switch_display(&id, 9, StreamUpdate::default())
        .unwrap_err();
    assert_eq!(
        (error.message.as_str(), error.status),
        ("Display not found.", 500)
    );
    assert!(!f.engine.switch_display("no such id", 1, update).unwrap());

    // Only sessions that show the display care about its geometry.
    let done = stream.log.lock().len();
    f.engine.refresh_display_geometry(1);
    assert_eq!(stream.log.lock().len(), done);
    f.screens.displays.lock().insert(2, ((1280, 720), true));
    f.engine.refresh_display_geometry(2);
    assert!(stream.did("config 1280x720@30 cursor=false wide=true"));
}

#[test]
fn updates_wait_for_the_stream_and_reach_it() {
    let f = fixture();
    let id = f.join(offer());
    let update = StreamUpdate {
        fps: Some(24),
        show_cursor: Some(true),
        ..Default::default()
    };
    assert!(f.engine.update_stream(&id, update).unwrap());
    let stream = f.screens.stream();
    assert_eq!(
        stream.log.lock()[1..],
        ["start", "config 1920x1080@24 cursor=true wide=false"]
    );
    let bitrate = StreamUpdate {
        max_bitrate_mbps: Some(3),
        update_bitrate: true,
        ..Default::default()
    };
    assert!(f.engine.update_stream(&id, bitrate).unwrap());
    assert!(f.links.last().called("limits 300000 3000000"));
    assert!(!f.engine.update_stream("no such id", bitrate).unwrap());
}

#[test]
fn cursor_shapes_are_sent_when_they_change() {
    let f = fixture();
    f.join_fully(offer());
    let link = f.links.last();
    let binaries = || {
        link.calls
            .lock()
            .iter()
            .filter(|call| call.starts_with("binary"))
            .cloned()
            .collect::<Vec<_>>()
    };
    std::thread::sleep(Duration::from_millis(80));
    assert!(binaries().is_empty());
    *f.shape.lock() = "text";
    eventually("the shape", || !binaries().is_empty());
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        binaries(),
        [format!("binary {:?}", encode_cursor_shape("text"))]
    );
    f.engine.broadcast_text("hello");
    f.engine.broadcast_binary(&[1, 2]);
    assert!(link.called("text hello") && link.called("binary [1, 2]"));
}

#[test]
fn status_rows_describe_each_session() {
    let f = fixture();
    let direct = f.join(offer());
    let tailnet = f.join(from_tailnet("n1", "100.64.0.1"));
    f.links.last().connect();
    let rows = f.engine.session_summaries();
    let row = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap().clone();
    assert!(rows[0]["id"].as_str() < rows[1]["id"].as_str());
    let mut expected = json!({
        "id": direct, "direct": true, "connectionState": "connecting", "iceState": "checking",
        "encoder": "VideoToolbox Low Latency", "framesEncoded": 0, "fps": 0.0,
    });
    assert_eq!(row(&direct), expected);
    expected["id"] = tailnet.clone().into();
    expected["direct"] = false.into();
    expected["connectionState"] = "connected".into();
    expected["iceState"] = "connected".into();
    expected["networkPath"] = "n1 relay:fra".into();
    assert_eq!(row(&tailnet), expected);

    let stats = f.engine.stats(&tailnet).unwrap();
    assert_eq!(stats["networkPath"], "n1 relay:fra");
    assert_eq!(stats["qualityLimitationReason"], "none");
    assert_eq!(stats["frameWidth"], 0);
    assert_eq!(f.engine.stats(&direct).unwrap().get("networkPath"), None);
    assert_eq!(f.engine.stats("no such id"), None);
}

#[test]
fn the_last_known_path_comes_from_the_viewers_tailnet_entry() {
    let path = |cur_addr: &str, relay: &str| {
        let (cur_addr, relay) = (Some(cur_addr.into()), Some(relay.into()));
        last_known_path(&TailNode {
            cur_addr,
            relay,
            ..Default::default()
        })
    };
    assert_eq!(path("192.168.1.2:41641", "fra").as_deref(), Some("direct"));
    assert_eq!(path(" ", "fra").as_deref(), Some("relay:fra"));
    assert_eq!(path("", ""), None);
    assert_eq!(last_known_path(&TailNode::default()), None);
}

#[test]
fn audio_needs_a_session() {
    let f = fixture();
    let id = f.join(offer());
    assert_eq!(
        f.engine.enable_audio(&id, "sdp").unwrap().as_deref(),
        Some("answer to sdp")
    );
    assert_eq!(f.engine.enable_audio("no such id", "sdp").unwrap(), None);
}

#[test]
fn dropping_the_engine_ends_every_session() {
    let f = fixture();
    f.join_fully(offer());
    f.join(offer());
    let links = f.links.0.lock().clone();
    drop(f.engine);
    assert!(links.iter().all(|link| link.called("close")));
    assert_eq!(f.told.lock().last().unwrap(), "all closed");
}

#[test]
fn the_test_pattern_travels_through_the_whole_engine() {
    let pattern = Arc::new(TestPattern {
        size: (1281, 720),
        refresh_hz: 60,
    });
    let f = fixture_showing(pattern, FakeScreens::new());
    let id = f.join(OfferRequest {
        max_capture_size: Some((640, 480)),
        ..offer()
    });
    let link = f.links.last();
    link.connect();
    eventually("a second of video", || link.frames.lock().len() >= 40);
    let stats = f.engine.stats(&id).unwrap();
    assert_eq!(
        (&stats["frameWidth"], &stats["frameHeight"]),
        (&json!(640), &json!(360))
    );
    assert!(stats["framesPerSecond"].as_f64().unwrap() > 20.0, "{stats}");
    let update = StreamUpdate {
        fps: Some(10),
        ..Default::default()
    };
    assert!(f.engine.update_stream(&id, update).unwrap());
    f.engine.close(&id);
    let count = link.frames.lock().len();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(link.frames.lock().len(), count);
}

#[test]
fn the_test_pattern_counts_and_moves() {
    let painter = Painter::new((320, 180)).unwrap();
    let hash = |frame| {
        let picture = painter.paint(frame).unwrap();
        let buffer: &CFRetained<_> = &picture;
        assert_eq!(objc2_core_video::CVPixelBufferGetWidth(buffer), 320);
        super::super::video::tests::luma(&picture)
    };
    let (first, second) = (hash(0), hash(1));
    assert_ne!(first, second);
    assert_eq!(first, hash(0));
    // White digit pixels on a black box in the top left corner.
    assert_eq!(first[0], 16);
    assert!(first[..320 * 14].contains(&235));
}
