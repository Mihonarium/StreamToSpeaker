//! A reader thread per connection that turns the channel into a queue of
//! events, so the protocol state machine can wait with timeouts without
//! ever leaving a half-read frame on the socket.
//!
//! The one thing the pump must do itself is the key switch of an in-band
//! re-handshake: frames after the switch point are encrypted under the new
//! keys, and the pump is the only party that decrypts. A hook runs inline
//! for every `noise/handshake` JSON message that arrives in transport mode.

use crossbeam_channel::{bounded, Receiver};
use log::debug;
use serde_json::Value;
use std::time::Instant;

/// Events a pump holds that haven't been read. When as many wait, it stops
/// reading the socket until one is taken: the peer then waits (TCP's own
/// flow control), where before every message it sent, up to 8 MiB each,
/// waited in the app's memory however many came.
const QUEUED_EVENTS: usize = 16;

use super::channel::{msg_type, ChannelReader, Incoming};
use super::handshake::ResolvedPsk;

#[derive(Debug)]
pub enum Event {
    Json { value: Value, received_at: Instant },
    Binary { data: Vec<u8>, received_at: Instant },
    /// A re-handshake finished inside the pump; keys are switched.
    Rehandshake(Result<(ResolvedPsk, [u8; 32]), String>),
    /// The connection ended (clean close or error text).
    Closed(Option<String>),
}

/// Called with the reader and the `noise/handshake` message. Returns the
/// event to emit, or `None` to pass the message through as plain JSON.
pub type HandshakeHook = Box<dyn FnMut(&mut ChannelReader, &Value) -> Option<Event> + Send>;

pub fn spawn_pump(mut reader: ChannelReader, name: &str, mut hook: HandshakeHook) -> Receiver<Event> {
    let (tx, rx) = bounded(QUEUED_EVENTS);
    let _ = std::thread::Builder::new().name(format!("sendspin-rx-{}", name)).spawn(move || loop {
        let ev = match reader.recv() {
            Ok(Incoming::Json { value, received_at, .. }) => {
                if msg_type(&value) == "noise/handshake" && reader.is_encrypted() {
                    match hook(&mut reader, &value) {
                        Some(ev) => ev,
                        None => Event::Json { value, received_at },
                    }
                } else {
                    Event::Json { value, received_at }
                }
            }
            Ok(Incoming::Binary { data, received_at }) => Event::Binary { data, received_at },
            Ok(Incoming::Closed) => {
                let _ = tx.send(Event::Closed(None));
                return;
            }
            Err(e) => {
                debug!("sendspin reader ended: {:#}", e);
                let _ = tx.send(Event::Closed(Some(format!("{:#}", e))));
                return;
            }
        };
        let failed = matches!(&ev, Event::Rehandshake(Err(_)));
        if tx.send(ev).is_err() || failed {
            // Receiver gone, or keys are now out of sync: stop reading.
            return;
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sendspin::ws::{encode_frame, WsRole};
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn a_peer_sending_while_nothing_reads_waits_for_room() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (ours, _) = listener.accept().unwrap();
        let events = spawn_pump(ChannelReader::plain_for_tests(ours), "test", Box::new(|_, _| None));
        let sent = QUEUED_EVENTS * 3;
        let writer = std::thread::spawn(move || {
            for i in 0..sent {
                let text = format!("{{\"type\":\"n\",\"i\":{i}}}");
                if peer.write_all(&encode_frame(0x1, text.as_bytes(), WsRole::Client)).is_err() {
                    break;
                }
            }
            peer
        });
        // Nothing reads for a while: the pump holds no more than its share.
        std::thread::sleep(Duration::from_millis(300));
        assert!(events.len() <= QUEUED_EVENTS, "{} queued", events.len());
        // Then everything arrives, in order.
        for i in 0..sent {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(Event::Json { value, .. }) => assert_eq!(value["i"], i),
                other => panic!("message {i}: {other:?}"),
            }
        }
        drop(writer.join().unwrap());
    }
}
