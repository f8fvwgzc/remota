//! How sessions end, or fail to begin.

use std::net::UdpSocket;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use remota_rtc::internals::{Dtls, PacketKind};

use crate::client::{Call, IPV4, Slice, config, new_engine, wait_for};

fn is_free(port: u16) -> bool {
    UdpSocket::bind((IPV4, port)).is_ok()
}

/// A process that another test starts holds copies of all sockets for a moment, so that a closed
/// port is not always free at once.
fn wait_until_free(port: u16) {
    wait_for("the port", || is_free(port));
}

#[test]
fn a_goodbye_ends_the_session_once() {
    let mut call = Call::connect(|_| {});
    let port = call.engine.local_port();
    assert!(!is_free(port));
    call.browser.dtls.close_notify().unwrap();
    call.browser.endpoint.flush(&mut call.browser.dtls);
    wait_for("the end", || call.events.disconnected() == 1);
    assert!(!call.engine.stats().connected);

    call.engine.close();
    assert_eq!(call.events.disconnected(), 1);
    wait_until_free(port);

    // Whatever is called now has no effect, and does not hang.
    call.engine.close();
    let slice = Slice::new(true, 64, 1);
    assert_eq!(call.engine.send_video_frame(&slice.frame(1)), Ok(0));
    assert_eq!(call.engine.send_audio_packet(&[1; 10], 1), Ok(()));
    call.engine.set_bitrate_limits(1, 2);
    let (sdp, ips) = (call.offer.to_sdp(), ["127.0.0.1".to_owned()]);
    for result in [
        call.engine.renegotiate_offer(&sdp, &ips),
        call.engine.handle_offer(&sdp, &ips),
    ] {
        assert_eq!(result.unwrap_err().0, "rc=-2");
    }
}

#[test]
fn an_engine_can_be_closed_from_an_event() {
    for drops_it in [false, true] {
        let mut call = Call::connect(|_| {});
        let port = call.engine.local_port();
        let is_done = Arc::new(AtomicBool::new(false));
        let (done, engine) = (Arc::clone(&is_done), Arc::clone(&call.engine));
        *call.events.when_disconnected.lock() = Some(Box::new(move || {
            if drops_it {
                // The last one: the test lets go of its own below.
                wait_for("the other owner", || Arc::strong_count(&engine) == 1);
                drop(engine);
            } else {
                engine.close();
            }
            done.store(true, Ordering::SeqCst);
        }));
        call.browser.dtls.close_notify().unwrap();
        call.browser.endpoint.flush(&mut call.browser.dtls);
        let Call { engine, events, .. } = call;
        let engine = (!drops_it).then_some(engine);
        wait_for("the event", || is_done.load(Ordering::SeqCst));
        wait_until_free(port);
        assert_eq!(events.disconnected(), 1);
        drop(engine);
    }
}

/// In the original a crash takes the whole program down. Here only the I/O thread dies.
#[test]
fn a_panic_on_the_io_thread_ends_the_session() {
    let mut call = Call::start(IPV4, |_| {});
    let port = call.engine.local_port();
    *call.events.when_connected.lock() = Some(Box::new(|| panic!("on purpose")));
    call.nominate(1);
    let events = &call.events;
    call.browser
        .run_until("the end", |_| events.disconnected() == 1);
    let stats = call.engine.stats();
    assert!(!stats.connected && !stats.ice_connected);
    wait_until_free(port);

    call.engine.close();
    assert_eq!((events.connected(), events.disconnected()), (1, 1));
}

/// Anyone who can fake the browser's address can send these.
#[test]
fn junk_records_from_the_peer_do_not_end_the_session() {
    let junk = [
        vec![0x16; 1700],
        vec![0x16; 13],
        vec![0x15, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 2, 40],
        vec![0x17, 0xfe, 0xfd, 0, 1, 0, 0, 0, 0, 0, 9, 0xff, 0xff, 1],
    ];
    let mut call = Call::start(IPV4, |offer| offer.max_message_size = Some(65_536));
    call.nominate(1);
    call.finish_handshake();
    for packet in &junk {
        call.browser.endpoint.send(packet);
    }
    // The channel opens only if the connection survived all of them.
    call.browser.open_channel("input");
    assert!(call.engine.stats().connected);
    assert_eq!(call.events.disconnected(), 0);
}

#[test]
fn closing_a_live_session_is_silent() {
    let call = Call::connect(|_| {});
    call.engine.close();
    assert_eq!(call.events.disconnected(), 0);
    let stats = call.engine.stats();
    assert!(!stats.connected && !stats.ice_connected);
}

#[test]
fn closing_during_the_handshake_is_quick() {
    let mut call = Call::start(IPV4, |_| {});
    let port = call.engine.local_port();
    call.nominate(1);
    call.browser.tick();
    call.browser.endpoint.receive_kind(PacketKind::Dtls);

    let started = Instant::now();
    call.engine.close();
    assert!(started.elapsed() < Duration::from_secs(1));
    wait_until_free(port);
    assert_eq!(
        (call.events.connected(), call.events.disconnected()),
        (0, 0)
    );
}

#[test]
fn the_wrong_ice_password_gets_no_answer() {
    let mut call = Call::start(IPV4, |_| {});
    let right = call.browser.login.clone();
    for (ufrag, pwd) in [
        (&right.engine_ufrag, "wrongwrongwrongwrongwron"),
        (&"wrong".to_owned(), &right.engine_pwd[..]),
    ] {
        call.browser.login.engine_ufrag = ufrag.clone();
        call.browser.login.engine_pwd = pwd.to_owned();
        for tag in 0..5 {
            let check = call.browser.login.check(tag, true);
            call.browser.endpoint.send(&check);
            call.browser.tick();
            // The engine sends checks of its own, but no responses.
            while let Some(packet) = call.browser.endpoint.receive() {
                assert!(packet.starts_with(&[0, 1]));
            }
        }
    }
    assert!(!call.engine.stats().ice_connected);
    assert_eq!(call.events.connected(), 0);

    // It was the password.
    call.browser.login = right;
    call.nominate(9);
    call.finish_handshake();
}

#[test]
fn the_wrong_certificate_is_not_trusted() {
    let stranger = Dtls::new().unwrap();
    let mut call = Call::start(IPV4, |offer| {
        offer.fingerprint = stranger.fingerprint().to_owned();
    });
    call.nominate(1);
    let events = &call.events;
    call.browser
        .run_until("the refusal", |_| events.disconnected() == 1);
    assert_eq!(events.connected(), 0);
    let stats = call.engine.stats();
    assert!(!stats.connected && !stats.dtls_connected);
    let slice = Slice::new(true, 64, 1);
    assert_eq!(call.engine.send_video_frame(&slice.frame(1)), Ok(0));

    // It stays that way.
    call.browser.run_for(Duration::from_millis(300));
    assert_eq!((events.connected(), events.disconnected()), (0, 1));
}

/// Open files and threads of this process.
fn usage() -> (usize, usize) {
    let files = std::fs::read_dir("/dev/fd").unwrap().count();
    (files, thread_count())
}

#[cfg(target_os = "macos")]
fn thread_count() -> usize {
    // SAFETY: the struct is plain integers.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = size_of_val(&info) as i32;
    // SAFETY: `info` is writable and `size` bytes long.
    let written = unsafe {
        let pid = libc::getpid();
        libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut info).cast(), size)
    };
    assert_eq!(written, size);
    info.pti_threadnum as usize
}

#[cfg(not(target_os = "macos"))]
fn thread_count() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

const ALONE: &str = "lifecycle::cycles_in_a_process_of_their_own";

#[test]
fn twenty_cycles_leave_nothing_behind() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([ALONE, "--exact", "--ignored"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
}

#[test]
#[ignore = "twenty_cycles_leave_nothing_behind runs it without other tests around"]
fn cycles_in_a_process_of_their_own() {
    let cycle = || {
        let mut call = Call::connect(|offer| offer.max_message_size = Some(1000));
        let slice = Slice::new(true, 3000, 1);
        let sent = call.engine.send_video_frame(&slice.frame(1)).unwrap();
        call.browser.receive_rtp(sent);
        call.engine.close();
        // One that never had an offer, and one that is dropped while it is waiting.
        drop(new_engine(&config(), &Arc::default()));
        drop(Call::start(IPV4, |_| {}));
    };
    cycle();
    let before = usage();
    for _ in 0..20 {
        cycle();
    }
    // A thread that was joined may take a moment to disappear from the count.
    wait_for("the threads", || usage().1 <= before.1);
    assert_eq!(usage(), before);
}
