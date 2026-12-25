//! Replays what the original C did, operation by operation: its return codes, the packets it sent,
//! the messages it delivered and its internal state.
//!
//! `tests/golden/sctp/*.trace` were recorded from the original's `sctp.c` and `sctp_data.c` with
//! inputs from fixed seeds. `@` starts a scenario. An unindented line is an operation, and the
//! indented lines below it are its results:
//!
//! - `new <name> <c|s> <port> <tag> <initial tsn> <cookie secret>`: a client or a server
//! - `feed <name> <now> <packet>` and `relay <name> <now> <sender> <index>`: one packet arrives,
//!   written out or as the n-th one that another endpoint sent
//! - `data <name> <now> <tsn> <stream> <ssn> <ppid> <flags> <payload>`: one DATA packet arrives
//! - `start`, `tick`, `text`, `bin`, `send` and `block`: the calls of the same meaning
//! - `= <code>`, `p <packet>`, `o <stream> <label>`, `m <stream> <ppid> <message>`, and the state
//!   fields that changed
//!
//! Bytes are hex, `-` for none, `~length:seed` for generated text, and
//! `<first 28 bytes>#<length>#<start of the SHA-256>` for long results.

use std::collections::HashMap;
use std::fmt::Write;

use sha2::{Digest, Sha256};

use super::crc32c::crc32c;
use super::*;

struct Endpoint {
    sctp: Association,
    sent: Vec<Vec<u8>>,
    last_state: Vec<String>,
    /// The transport refused packets since the last tick, so the next one may send without a
    /// timer.
    refused: bool,
}

#[test]
fn replays_the_recorded_original() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/sctp");
    let mut traces: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "trace"))
        .collect();
    // A longer recording that is not kept in the repository.
    traces.extend(std::env::var_os("REMOTA_SCTP_TRACE").map(Into::into));
    assert!(traces.len() >= 5);
    for path in traces {
        let trace = std::fs::read_to_string(&path).unwrap();
        let operations = replay(&trace, &path.display().to_string());
        assert!(operations > 0);
        println!("{}: {operations} operations match", path.display());
    }
}

/// Runs every operation of `trace` and compares its results. Returns how many there were.
fn replay(trace: &str, name: &str) -> usize {
    let mut endpoints = HashMap::new();
    let mut lines = trace.lines().enumerate().peekable();
    // A recording abbreviates long packets and messages, or writes everything out.
    let abbreviate = match lines.next() {
        Some((_, "# short")) => true,
        Some((_, "# full")) => false,
        other => panic!("{name}: unknown header {other:?}"),
    };
    let mut operations = 0;
    let mut scenario = "";
    while let Some((number, line)) = lines.next() {
        if let Some(title) = line.strip_prefix("@ ") {
            scenario = title;
            endpoints.clear();
            continue;
        }
        let expected: Vec<&str> =
            std::iter::from_fn(|| lines.next_if(|(_, line)| line.starts_with(' ')))
                .map(|(_, line)| line.trim_start())
                .collect();
        let actual = run(line, &mut endpoints, abbreviate);
        assert!(
            actual == expected,
            "{name}:{}: {scenario}\n{line:.300}\n--- original\n{:.2000}\n--- port\n{:.2000}",
            number + 1,
            expected.join("\n"),
            actual.join("\n"),
        );
        operations += 1;
    }
    operations
}

/// Runs one operation and describes its results the way the recording does.
fn run(line: &str, endpoints: &mut HashMap<String, Endpoint>, abbreviate: bool) -> Vec<String> {
    let words: Vec<&str> = line.split(' ').collect();
    let number = |i: usize| -> u64 { words[i].parse().unwrap() };
    let mut out = Vec::new();
    if words[0] == "crc" {
        out.push(format!("= {:08x}", crc32c(&[&bytes(words[1])])));
        return out;
    }
    if words[0] == "new" {
        let port = number(3) as u16;
        let config = Config {
            local_port: port,
            remote_port: port,
            is_client: words[2] == "c",
        };
        let word = |i: usize| u32::from_str_radix(words[i], 16).unwrap();
        let secrets = Secrets {
            vtag: word(4),
            init_tsn: word(5),
            cookie: Zeroizing::new(bytes(words[6]).try_into().unwrap()),
        };
        let endpoint = Endpoint {
            sctp: Association::with_secrets(config, secrets),
            sent: Vec::new(),
            last_state: Vec::new(),
            refused: false,
        };
        endpoints.insert(words[1].to_owned(), endpoint);
    }
    let relayed = (words[0] == "relay")
        .then(|| endpoints[words[3]].sent[words[4].parse::<usize>().unwrap()].clone());
    let endpoint = endpoints.get_mut(words[1]).unwrap();
    let was_closed = endpoint.sctp.state == State::Closed;
    let feed = |sctp: &mut Association, packet: &[u8], now_ms| {
        // The original's return codes.
        match sctp.handle_packet(packet, now_ms) {
            Ok(()) => 0,
            Err(PacketError::TooShort) => -1,
            Err(PacketError::BadChecksum) => -2,
            Err(PacketError::BadChunkLength) => -3,
            Err(PacketError::Rejected) => -4,
        }
    };
    let queue = |result| match result {
        Ok(()) => 0,
        Err(SendError::TooLong) => -1,
        Err(SendError::NotOpen) => -2,
        Err(SendError::QueueFull) => -3,
    };
    let sctp = &mut endpoint.sctp;
    let code = match words[0] {
        "new" => None,
        "start" => {
            sctp.start(number(2));
            None
        }
        "feed" => Some(feed(sctp, &bytes(words[3]), number(2))),
        "relay" => Some(feed(sctp, &relayed.unwrap(), number(2))),
        "data" => {
            let tsn = u32::from_str_radix(words[3], 16).unwrap();
            let chunk = wire::chunk(
                wire::DATA,
                number(7) as u8,
                &[
                    &tsn.to_be_bytes(),
                    &(number(4) as u16).to_be_bytes(),
                    &(number(5) as u16).to_be_bytes(),
                    &(number(6) as u32).to_be_bytes(),
                    &bytes(words[8]),
                ],
            );
            let packet = wire::packet(5000, 5000, sctp.local_vtag, &chunk);
            Some(feed(sctp, &packet, number(2)))
        }
        "tick" => {
            tick(endpoint, number(2));
            None
        }
        "text" => {
            let text = String::from_utf8(bytes(words[2])).unwrap();
            Some(queue(sctp.channel().send_text(&text)))
        }
        "bin" => Some(queue(sctp.channel().send_binary(&bytes(words[2])))),
        "send" => {
            let (stream_id, ppid) = (number(3) as u16, number(4) as u32);
            let result = sctp.send_message(stream_id, ppid, &bytes(words[5]), number(2));
            Some(match result {
                Ok(()) => 0,
                Err(SendError::QueueFull) => -2,
                Err(_) => -1,
            })
        }
        "block" => {
            sctp.set_writable(words[2] == "0");
            endpoint.refused |= words[2] == "1";
            None
        }
        other => panic!("unknown operation {other}"),
    };
    out.extend(code.map(|code| format!("= {code}")));
    describe(endpoint, was_closed, abbreviate, &mut out);
    out
}

/// Also checks that the deadline is neither late nor in the past.
fn tick(endpoint: &mut Endpoint, now_ms: u64) {
    let sctp = &mut endpoint.sctp;
    let due = sctp.next_timeout().is_some_and(|at| now_ms >= at);
    let (_, _, queued, _) = sctp.channel.snapshot();
    let before = state(sctp);
    sctp.tick(now_ms);
    if !due && queued == 0 && !endpoint.refused {
        assert_eq!(state(sctp), before, "changed before the deadline");
        assert!(sctp.packets.is_empty(), "sent before the deadline");
    }
    assert!(sctp.next_timeout().is_none_or(|at| at > now_ms));
    endpoint.refused = !sctp.writable;
}

fn describe(endpoint: &mut Endpoint, was_closed: bool, abbreviate: bool, out: &mut Vec<String>) {
    let sctp = &mut endpoint.sctp;
    let show = |bytes: &[u8]| {
        if abbreviate {
            abbreviated(bytes)
        } else {
            hex(bytes)
        }
    };
    while let Some(packet) = sctp.poll_packet() {
        out.push(format!("p {}", show(&packet)));
        endpoint.sent.push(packet);
    }
    let mut closed = false;
    while let Some(event) = sctp.poll_event() {
        match event {
            Event::Open { stream_id, label } => {
                out.push(format!("o {stream_id} {}", show(label.as_bytes())));
            }
            Event::Message {
                stream_id,
                ppid,
                data,
            } => out.push(format!("m {stream_id} {ppid} {}", show(&data))),
            Event::Closed => closed = true,
        }
    }
    assert_eq!(closed, !was_closed && sctp.state == State::Closed);
    // Only the fields that changed are recorded.
    let state: Vec<String> = state(sctp).split(' ').map(str::to_owned).collect();
    let changed: Vec<&str> = state
        .iter()
        .enumerate()
        .filter(|(i, field)| endpoint.last_state.get(*i) != Some(field))
        .map(|(_, field)| field.as_str())
        .collect();
    if !changed.is_empty() {
        out.push(changed.join(" "));
        endpoint.last_state = state;
    }
}

const SHORT: usize = 64;

fn abbreviated(bytes: &[u8]) -> String {
    if bytes.len() <= SHORT {
        return hex(bytes);
    }
    let digest = Sha256::digest(bytes);
    format!(
        "{}#{}#{}",
        hex(&bytes[..28]),
        bytes.len(),
        hex(&digest[..8])
    )
}

fn hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "-".to_owned();
    }
    bytes.iter().fold(String::new(), |mut out, byte| {
        write!(out, "{byte:02x}").unwrap();
        out
    })
}

/// Hex, or `~length:seed` for generated printable text.
fn bytes(word: &str) -> Vec<u8> {
    if word == "-" {
        return Vec::new();
    }
    if let Some((len, seed)) = word.strip_prefix('~').and_then(|w| w.split_once(':')) {
        let seed: usize = seed.parse().unwrap();
        return (0..len.parse().unwrap())
            .map(|i: usize| 0x20 + ((seed + i * 7 + (i >> 8)) % 95) as u8)
            .collect();
    }
    let nibble = |c: u8| char::from(c).to_digit(16).unwrap() as u8;
    let (pairs, _) = word.as_bytes().as_chunks();
    pairs
        .iter()
        .map(|&[high, low]| nibble(high) << 4 | nibble(low))
        .collect()
}

/// Everything the original's struct holds, with the per-chunk and per-stream parts hashed.
fn state(sctp: &Association) -> String {
    let (tx, rx) = (&sctp.tx, &sctp.rx);
    let mut hash = 2_166_136_261u32;
    let mut mix = |value: u32| hash = (hash ^ value).wrapping_mul(16_777_619);
    for (incoming, outgoing) in rx.next_ssn.iter().zip(&tx.next_ssn) {
        mix((*incoming).into());
        mix((*outgoing).into());
    }
    for chunk in &tx.chunks {
        mix(chunk.tsn);
        mix(chunk.ppid);
        mix(chunk.stream_id.into());
        mix(chunk.ssn.into());
        mix(chunk.data.len() as u32);
        mix(chunk.flags.into());
        mix(chunk.acked.into());
        mix(chunk.misses.into());
    }
    for (i, slot) in rx.slots.iter().enumerate() {
        let Some(slot) = slot else { continue };
        mix(i as u32);
        mix(slot.tsn);
        mix(slot.chunk.is_none().into());
        if let Some(chunk) = &slot.chunk {
            mix(chunk.stream_id.into());
            mix(chunk.ssn.into());
            mix(chunk.ppid);
            mix(chunk.flags.into());
            mix(chunk.data.len() as u32);
        }
    }
    let timer = |at: Option<u64>| at.map_or("-".to_owned(), |at| at.to_string());
    let (established, stream_id, queued, queued_bytes) = sctp.channel.snapshot();
    format!(
        "st={} pv={:08x} tsn={:08x} cum={:08x} rw={} cw={} ss={} fl={} t1={} t3={} sk={} rto={} un={} \
         dup={} tx={}/{} q={}/{} est={} dc={} rx={} h={hash:08x}",
        sctp.state as u8,
        sctp.peer_vtag,
        tx.next_tsn,
        rx.cum_tsn,
        tx.peer_rwnd,
        tx.cwnd,
        tx.ssthresh,
        tx.flight_bytes,
        timer(sctp.t1),
        timer(tx.t3),
        timer(rx.sack_at),
        sctp.rto_ms,
        rx.unacked_chunks,
        rx.duplicates.len(),
        tx.in_flight,
        tx.chunks.len(),
        queued,
        queued_bytes,
        u8::from(established),
        timer(stream_id.map(u64::from)),
        rx.partial.as_ref().map_or(0, |m| m.data.len() + 1),
    )
}
