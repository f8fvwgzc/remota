//! The data channel, in both directions.

use remota_rtc::DATACHANNEL_MAX_MESSAGE;

use crate::client::{Call, field};

fn connect() -> Call {
    let mut call = Call::connect(|offer| offer.max_message_size = Some(DATACHANNEL_MAX_MESSAGE));
    assert_eq!(field(&call.answer, "a=sctp-port:"), "5000");
    let refused = call.engine.send_datachannel_text("too early").unwrap_err();
    assert_eq!(refused.0, "data channel is not open");

    call.browser.open_channel("input");
    call.stats_when("the channel", |stats| {
        stats.sctp_connected && stats.datachannel_open
    });
    assert_eq!(*call.events.labels.lock(), ["input"]);
    call
}

#[test]
fn messages_go_both_ways() {
    let mut call = connect();
    let channel = call.browser.sctp.as_ref().unwrap().channel();
    channel.send_text(r#"{"type":"ping"}"#).unwrap();
    call.engine
        .send_datachannel_text(r#"{"type":"pong"}"#)
        .unwrap();
    call.engine
        .send_datachannel_binary(&[1, 2, 0, 255])
        .unwrap();

    let events = &call.events;
    call.browser.run_until("the messages", |browser| {
        browser.messages.len() == 2 && events.messages.lock().len() == 1
    });
    assert_eq!(*events.messages.lock(), [br#"{"type":"ping"}"#]);
    assert_eq!(
        call.browser.messages,
        [&br#"{"type":"pong"}"#[..], &[1, 2, 0, 255]]
    );
}

#[test]
fn the_largest_message_arrives_whole() {
    let mut call = connect();
    let message = |seed: usize| -> Vec<u8> {
        (0..DATACHANNEL_MAX_MESSAGE)
            .map(|i| (i * 7 + i / 256 + seed) as u8)
            .collect()
    };
    let (there, back) = (message(1), message(2));
    let channel = call.browser.sctp.as_ref().unwrap().channel();
    channel.send_binary(&there).unwrap();
    call.engine.send_datachannel_binary(&back).unwrap();

    let events = &call.events;
    call.browser.run_until("the messages", |browser| {
        !browser.messages.is_empty() && !events.messages.lock().is_empty()
    });
    // No `assert_eq!`: it would print half a megabyte.
    assert!(*events.messages.lock() == [there]);
    assert!(call.browser.messages == [back]);

    let too_long = vec![0; DATACHANNEL_MAX_MESSAGE + 1];
    assert!(call.engine.send_datachannel_binary(&too_long).is_err());
}

/// `test_peer_max_message_size_enforcement` in the original's tests/test_sctp.c.
#[test]
fn the_limit_of_the_peer_is_respected() {
    let call = Call::start(crate::client::IPV4, |offer| {
        offer.max_message_size = Some(1024);
    });
    let result = |len| call.engine.send_datachannel_text(&"A".repeat(len));
    assert_eq!(
        result(1025).unwrap_err().0,
        "data channel message is too long"
    );
    // The size is fine, but there is no connection yet.
    assert_eq!(result(1024).unwrap_err().0, "not connected");
}

#[test]
fn without_an_offered_channel_nothing_can_be_sent() {
    let call = Call::connect(|_| {});
    let refused = call.engine.send_datachannel_text("hello").unwrap_err();
    assert_eq!(refused.0, "no data channel was negotiated");
}
