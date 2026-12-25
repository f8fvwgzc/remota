//! Ports `HostHTTPServerTransferTests` and the upload and download half of `HostHTTPServerTests`.

use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use remota_core::pacer::{
    COOLDOWN_NS, INITIAL_BYTES_PER_SEC, MAX_WAIT_NS, MIN_BYTES_PER_SEC, TransferPacer,
};

use super::{Fixture, eventually, payload};

fn size_of(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |meta| meta.len())
}

#[test]
fn expect_continue_is_answered_before_the_body() {
    let fixture = Fixture::new();
    let mut client = fixture.connect();
    let body = payload(64 * 1024);
    client.write(format!(
        "{}X-Filename: expect.bin\r\nContent-Length: {}\r\nExpect: 100-continue\r\n\r\n",
        fixture.raw("POST", "/api/files/upload"),
        body.len()
    ));
    assert_eq!(client.response().status, 100);
    client.write(&body);
    let response = client.response();
    assert_eq!(
        (response.status, response.json()["size"].as_u64()),
        (200, Some(65536))
    );
    assert_eq!(fs::read(fixture.upload_path("expect.bin")).unwrap(), body);
}

#[test]
fn a_refused_expect_continue_gets_the_final_answer_only() {
    let fixture = Fixture::new();
    let mut client = fixture.connect();
    client.write("POST /api/files/upload HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n");
    let response = client.response();
    assert_eq!(
        (response.status, response.header("connection")),
        (403, "close")
    );
}

#[test]
fn chunked_uploads() {
    let fixture = Fixture::new();
    let large = payload(8 * 1024 * 1024 + 37);
    let cases: [Vec<&[u8]>; 4] = [
        vec![b"hello"],
        vec![b"one", b"two", b"three"],
        vec![],
        large.chunks(65536).collect(),
    ];
    for (i, chunks) in cases.iter().enumerate() {
        let name = format!("chunk-{i}.bin");
        let mut client = fixture.connect();
        client.write(format!(
            "{}X-Filename: {name}\r\nTransfer-Encoding: chunked\r\n\r\n",
            fixture.raw("POST", "/api/files/upload")
        ));
        chunks.iter().for_each(|chunk| client.write_chunk(chunk));
        client.write("0\r\n\r\n");
        let expected = chunks.concat();
        let response = client.response();
        assert_eq!(response.status, 200);
        assert_eq!(
            response.json()["size"].as_u64(),
            Some(expected.len() as u64)
        );
        assert!(fs::read(fixture.upload_path(&name)).unwrap() == expected);
    }
}

#[test]
fn a_malformed_chunk_removes_the_partial_file() {
    let fixture = Fixture::new();
    let mut client = fixture.connect();
    client.write(format!(
        "{}X-Filename: malformed.bin\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\ninvalid\r\n",
        fixture.raw("POST", "/api/files/upload")
    ));
    let response = client.response();
    assert_eq!(
        (response.status, response.error().as_str()),
        (400, "Invalid HTTP request body.")
    );
    assert!(!fixture.upload_path("malformed.bin").exists());
    assert_eq!(fixture.get("/").status, 200);
}

#[test]
fn upload_headers_reach_the_transfer_host() {
    let fixture = Fixture::new();
    let upload = || fixture.local("POST", "/api/files/upload");
    let response = upload()
        .header("x-filename", "file.txt")
        .header("X-Relative-Path", "My%20Folder/sub/file.txt")
        .header("X-Transfer-Id", "job_42-abc")
        .header("X-Destination", "Folder")
        .header("X-Destination-Path", "/tmp/x")
        .body("nested folder payload")
        .send();
    assert_eq!(response.status, 200);
    let answer = response.json();
    assert_eq!(
        (&answer["name"], &answer["size"]),
        (&"file.txt".into(), &21.into())
    );
    assert_eq!(answer["path"], "My%20Folder/sub/file.txt");
    assert_eq!(answer["destination"], "folder");
    let request = fixture.transfer.requests.lock().pop().unwrap();
    assert_eq!(
        (request.filename.as_str(), request.destination.as_str()),
        ("file.txt", "folder")
    );
    assert_eq!(
        request.relative_path.as_deref(),
        Some("My%20Folder/sub/file.txt")
    );
    assert_eq!(request.transfer_id.as_deref(), Some("job_42-abc"));
    assert_eq!(request.destination_path.as_deref(), Some("/tmp/x"));
    assert!(!request.is_directory);

    // The transfer host's refusals are passed on.
    let refused = upload()
        .header("X-Relative-Path", "../evil.txt")
        .body("x")
        .send();
    assert_eq!(
        (refused.status, refused.error().as_str()),
        (400, "Invalid relative path.")
    );

    // Defaults.
    assert_eq!(upload().body("x").send().json()["destination"], "downloads");
    let request = fixture.transfer.requests.lock().pop().unwrap();
    assert_eq!(
        (request.filename.as_str(), request.relative_path),
        ("file", None)
    );
}

#[test]
fn directory_entries_have_no_body() {
    let fixture = Fixture::new();
    let response = fixture
        .local("POST", "/api/files/upload")
        .header("X-Filename", "empty")
        .header("X-Entry-Type", "Directory")
        .send();
    assert_eq!(
        (response.status, response.json()["size"].as_u64()),
        (200, Some(0))
    );
    assert!(fixture.upload_path("empty").is_dir());
    assert!(eventually(|| fixture
        .transfer
        .leases
        .load(Ordering::SeqCst)
        == 0));
}

#[test]
fn large_uploads_and_downloads_arrive_whole() {
    let fixture = Fixture::new();
    let body = payload(8 * 1024 * 1024 + 73);
    let response = fixture
        .local("POST", "/api/files/upload")
        .header("X-Filename", "large.bin")
        .body(body.clone())
        .send();
    assert_eq!(response.json()["size"].as_u64(), Some(body.len() as u64));
    assert!(fs::read(fixture.upload_path("large.bin")).unwrap() == body);

    fixture.offer_download("known", "文件 café.png", &body);
    let response = fixture.get("/api/files/download?token=known");
    assert_eq!(response.status, 200);
    assert!(response.body == body);
    assert_eq!(response.header("content-type"), "application/octet-stream");
    assert_eq!(
        response.header("content-disposition"),
        "attachment; filename=\"__ caf_.png\"; filename*=UTF-8''%E6%96%87%E4%BB%B6%20caf%C3%A9.png"
    );
    // As in the original, a range is ignored and the whole file is sent.
    let ranged = fixture
        .local("GET", "/api/files/download?token=known")
        .header("Range", "bytes=0-9")
        .send();
    assert_eq!((ranged.status, ranged.body.len()), (200, body.len()));
    for path in ["/api/files/download?token=unknown", "/api/files/download"] {
        let missing = fixture.get(path);
        assert_eq!(
            (missing.status, missing.error().as_str()),
            (404, "File is no longer available.")
        );
    }
}

#[test]
fn a_fifo_is_refused_without_waiting_for_a_writer() {
    let fixture = Fixture::new();
    let path = fixture.offer_download("known", "fifo", b"");
    fs::remove_file(&path).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut client = fixture.connect();
    client.write(format!(
        "{}\r\n",
        fixture.raw("GET", "/api/files/download?token=known")
    ));
    if !client.is_readable_within(Duration::from_secs(2)) {
        // Release the blocked reader, so that the server can stop.
        drop(File::options().read(true).write(true).open(&path));
        panic!("the download waited for a FIFO writer");
    }
    assert_eq!(client.response().status, 404);
}

#[test]
fn a_lost_client_leaves_no_partial_file() {
    let fixture = Fixture::new();
    let chunk = payload(65536);
    for (name, framing, reset) in [
        ("closed.bin", "Content-Length: 8388608\r\n\r\n", false),
        ("reset.bin", "Content-Length: 8388608\r\n\r\n", true),
        (
            "chunked.bin",
            "Transfer-Encoding: chunked\r\n\r\n10000\r\n",
            false,
        ),
    ] {
        let file = fixture.upload_path(name);
        let mut client = fixture.connect();
        client.write(format!(
            "{}X-Filename: {name}\r\n{framing}",
            fixture.raw("POST", "/api/files/upload")
        ));
        client.write(&chunk);
        if framing.contains("chunked") {
            client.write("\r\n");
        }
        assert!(
            eventually(|| size_of(&file) == 65536),
            "{name} is written as it arrives"
        );
        assert_eq!(fixture.transfer.leases.load(Ordering::SeqCst), 1);
        if reset {
            client.reset();
        } else {
            drop(client);
        }
        assert!(eventually(|| !file.exists()), "{name}");
        assert!(eventually(|| fixture
            .transfer
            .leases
            .load(Ordering::SeqCst)
            == 0));
        assert_eq!(fixture.get("/").status, 200);
    }
}

/// How many descriptors of this process refer to `file`.
fn open_descriptors(file: &fs::Metadata) -> usize {
    let is_same = |fd| {
        // SAFETY: `fstat` accepts any number as a descriptor, and `stat` is plain data.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `stat` is a valid place for the result.
        let found = unsafe { libc::fstat(fd, &mut stat) } == 0;
        found && stat.st_ino == file.ino() && stat.st_dev as u64 == file.dev()
    };
    (0..4096).filter(|fd| is_same(*fd)).count()
}

#[test]
fn a_stalled_download_blocks_nobody_and_closes_its_file() {
    let fixture = Fixture::new();
    let path = fixture.offer_download("known", "big.bin", b"");
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    let file = fs::metadata(&path).unwrap();
    let mut client = fixture.connect();
    client.write(format!(
        "{}\r\n",
        fixture.raw("GET", "/api/files/download?token=known")
    ));
    assert_eq!(client.try_response(true).unwrap().status, 200);
    assert_eq!(open_descriptors(&file), 1);
    let start = Instant::now();
    assert_eq!(fixture.get("/api/status").status, 200);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(open_descriptors(&file), 1, "the download is still stalled");
    client.reset();
    assert!(eventually(|| open_descriptors(&file) == 0));
}

#[test]
fn twenty_concurrent_mixed_requests() {
    let fixture = Fixture::new();
    thread::scope(|scope| {
        for i in 0..20 {
            let fixture = &fixture;
            scope.spawn(move || match i % 3 {
                0 => assert_eq!(fixture.get("/style.css").body, b"fixture:style.css"),
                1 => assert_eq!(fixture.get("/api/state").json()["path"], "/api/state"),
                _ => {
                    let name = format!("concurrent-{i}.bin");
                    let body = payload(128 * 1024 + i);
                    let upload = fixture.local("POST", "/api/files/upload");
                    let response = upload.header("X-Filename", &name).body(body.clone()).send();
                    assert_eq!(response.status, 200);
                    assert!(fs::read(fixture.upload_path(&name)).unwrap() == body);
                }
            });
        }
    });
}

#[test]
fn pacer_state_machine() {
    const SECOND: u64 = 1_000_000_000;
    let time = Arc::new(AtomicU64::new(10 * SECOND));
    let clock = time.clone();
    let pacer = TransferPacer::with_clock(Box::new(move || clock.load(Ordering::Relaxed)));
    let advance = |ns| time.fetch_add(ns, Ordering::Relaxed);
    let delay = |bytes| {
        pacer
            .reserve_deadline_ns(bytes)
            .saturating_sub(time.load(Ordering::Relaxed))
    };

    // Congestion means nothing without a session, and a new session is not limited.
    pacer.note_congestion();
    assert_eq!((pacer.current_cap(), delay(65536)), (0, 0));
    pacer.session_started();
    assert_eq!((pacer.current_cap(), delay(65536)), (0, 0));

    // The first congestion sets the cap. More within the cooldown do not lower it.
    pacer.note_congestion();
    for step in [100_000_000, 399_000_000] {
        advance(step);
        pacer.note_congestion();
        assert_eq!(pacer.current_cap(), INITIAL_BYTES_PER_SEC);
    }
    advance(1_000_000);
    for expected in [
        INITIAL_BYTES_PER_SEC / 2,
        MIN_BYTES_PER_SEC,
        MIN_BYTES_PER_SEC,
    ] {
        pacer.note_congestion();
        assert_eq!(pacer.current_cap(), expected);
        advance(COOLDOWN_NS);
    }
    let delays = [delay(65536), delay(65536), delay(65536)];
    assert!(0 < delays[0] && delays[0] < delays[1] && delays[2] > MAX_WAIT_NS);

    // Two calm seconds later it starts to rise, until there is no cap.
    advance(1_400_000_000);
    delay(1);
    assert_eq!(pacer.current_cap(), MIN_BYTES_PER_SEC);
    advance(100_000_000);
    delay(1);
    assert_eq!(pacer.current_cap(), MIN_BYTES_PER_SEC * 3 / 2);
    let mut previous = pacer.current_cap();
    for _ in 0..30 {
        advance(SECOND);
        delay(1);
        if pacer.current_cap() == 0 {
            break;
        }
        assert!(pacer.current_cap() > previous);
        previous = pacer.current_cap();
    }
    assert_eq!((pacer.current_cap(), delay(65536)), (0, 0));

    // A long idle time lifts the cap in one call, and so does the last session ending.
    pacer.note_congestion();
    advance(60 * SECOND);
    assert_eq!((delay(65536), pacer.current_cap()), (0, 0));
    pacer.note_congestion();
    pacer.session_started();
    pacer.session_ended();
    assert_eq!(pacer.current_cap(), INITIAL_BYTES_PER_SEC);
    pacer.session_ended();
    assert_eq!(pacer.current_cap(), 0);
    pacer.session_ended();
    pacer.note_congestion();
    assert_eq!(pacer.current_cap(), 0);
}

/// Uploads and downloads `body` at the same time and returns how long both took.
fn transfer_both_ways(fixture: &Fixture, name: &str, body: &[u8]) -> Duration {
    fixture.offer_download(name, name, body);
    let start = Instant::now();
    thread::scope(|scope| {
        scope.spawn(|| {
            let path = format!("/api/files/download?token={name}");
            assert!(fixture.get(&path).body == body);
        });
        let upload = fixture
            .local("POST", "/api/files/upload")
            .header("X-Filename", name);
        assert_eq!(upload.body(body).send().status, 200);
    });
    assert!(fs::read(fixture.upload_path(name)).unwrap() == body);
    start.elapsed()
}

#[test]
fn congestion_slows_transfers_until_the_session_ends() {
    let fixture = Fixture::new();
    let megabytes = |count: usize| payload(count * 1024 * 1024);
    let free = transfer_both_ways(&fixture, "free.bin", &megabytes(16));
    assert!(free < Duration::from_secs(1), "32 MB took {free:?}");

    fixture.pacer.session_started();
    fixture.pacer.note_congestion();
    let paced = transfer_both_ways(&fixture, "paced.bin", &megabytes(2));
    // 4 MB at 2 MB/s, rising after two calm seconds.
    assert!(
        paced > Duration::from_millis(1200) && paced < Duration::from_secs(4),
        "{paced:?}"
    );

    fixture.pacer.session_ended();
    let restored = transfer_both_ways(&fixture, "restored.bin", &megabytes(8));
    assert!(
        restored < Duration::from_millis(500),
        "16 MB took {restored:?}"
    );
}

/// Ports `testHTTPTransferPacerEightConcurrentStreamsRespectFloorCap`, through the server.
#[test]
fn eight_transfers_share_one_cap() {
    let fixture = Fixture::new();
    fixture.pacer.session_started();
    fixture.pacer.note_congestion();
    for _ in 0..2 {
        thread::sleep(Duration::from_nanos(COOLDOWN_NS));
        fixture.pacer.note_congestion();
    }
    assert_eq!(fixture.pacer.current_cap(), MIN_BYTES_PER_SEC);
    let body = payload(128 * 1024);
    let start = Instant::now();
    thread::scope(|scope| {
        for i in 0..8 {
            let (fixture, body) = (&fixture, &body);
            scope.spawn(move || {
                let token = format!("floor-{i}");
                fixture.offer_download(&token, "floor.bin", body);
                let path = format!("/api/files/download?token={token}");
                assert!(fixture.get(&path).body == *body);
            });
        }
    });
    // 1 MB at 512 KB/s.
    let elapsed = start.elapsed();
    assert!(
        elapsed > Duration::from_millis(1600) && elapsed < Duration::from_secs(4),
        "{elapsed:?}"
    );
}

#[test]
fn concurrent_transfers_survive_changing_caps() {
    let fixture = Fixture::new();
    let body = payload(1024 * 1024);
    thread::scope(|scope| {
        for i in 0..3 {
            let (fixture, body) = (&fixture, &body);
            scope.spawn(move || transfer_both_ways(fixture, &format!("stress-{i}.bin"), body));
        }
        fixture.pacer.session_started();
        fixture.pacer.note_congestion();
        thread::sleep(Duration::from_nanos(COOLDOWN_NS));
        fixture.pacer.note_congestion();
        thread::sleep(Duration::from_millis(60));
        fixture.pacer.session_ended();
    });
    assert_eq!(fixture.pacer.current_cap(), 0);
}

#[test]
fn stopping_interrupts_a_paced_transfer() {
    let fixture = Fixture::new();
    fixture.pacer.session_started();
    fixture.pacer.note_congestion();
    // Several seconds of debt, so that the first block has to wait for long.
    fixture.pacer.reserve_deadline_ns(12 * 1024 * 1024);
    fixture.offer_download("paced", "paced.bin", &payload(256 * 1024));
    let mut client = fixture.connect();
    client.write(format!(
        "{}\r\n",
        fixture.raw("GET", "/api/files/download?token=paced")
    ));
    assert_eq!(client.try_response(true).unwrap().status, 200);
    let mut upload = fixture.connect();
    upload.write(format!(
        "{}X-Filename: paced-up.bin\r\nContent-Length: 65536\r\n\r\n",
        fixture.raw("POST", "/api/files/upload")
    ));
    upload.write(payload(65536));
    assert!(eventually(|| fixture.upload_path("paced-up.bin").exists()));
    thread::sleep(Duration::from_millis(30));
    let start = Instant::now();
    fixture.server.stop();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "{:?}",
        start.elapsed()
    );
    assert!(!fixture.upload_path("paced-up.bin").exists());
}
