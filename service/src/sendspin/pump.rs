//! A reader thread per connection that turns the channel into a queue of
//! events, so the protocol state machine can wait with timeouts without
//! ever leaving a half-read frame on the socket.
//!
//! The one thing the pump must do itself is the key switch of an in-band
//! re-handshake: frames after the switch point are encrypted under the new
//! keys, and the pump is the only party that decrypts. A hook runs inline
//! for every `noise/handshake` JSON message that arrives in transport mode.

use crossbeam_channel::{bounded, Receiver, RecvTimeoutError};
use log::debug;
use serde_json::Value;
use std::time::{Duration, Instant};

/// At most two complete messages await the consumer, one queued and one
/// in the reader. Both obey the control or binary message limit.
const QUEUED_EVENTS: usize = 1;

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

/// Keep JSON as bytes while the consumer is paused. Its decoded object tree
/// can be much larger than its text. Binary messages keep their exact payload.
enum Queued {
    Control { text: Box<str>, received_at: Instant },
    Other(Event),
}

pub struct Events(Receiver<Queued>);

impl Events {
    pub fn recv_timeout(&self, wait: Duration) -> Result<Event, RecvTimeoutError> {
        Ok(match self.0.recv_timeout(wait)? {
            Queued::Control { text, received_at } => match serde_json::from_str(&text) {
                Ok(value) => Event::Json { value, received_at },
                Err(err) => Event::Closed(Some(err.to_string())),
            },
            Queued::Other(event) => event,
        })
    }
}

pub fn spawn_pump(mut reader: ChannelReader, name: &str, mut hook: HandshakeHook) -> Events {
    let (tx, rx) = bounded(QUEUED_EVENTS);
    let _ = std::thread::Builder::new().name(format!("sendspin-rx-{}", name)).spawn(move || loop {
        let queued = match reader.recv() {
            Ok(Incoming::Json { value, raw, received_at }) => {
                let rekey = if msg_type(&value) == "noise/handshake" && reader.is_encrypted() {
                    hook(&mut reader, &value)
                } else { None };
                match rekey {
                    Some(event) => Queued::Other(event),
                    None => Queued::Control { text: raw.into_boxed_str(), received_at },
                }
            }
            Ok(Incoming::Binary { data, received_at }) => Queued::Other(Event::Binary { data, received_at }),
            Ok(Incoming::Closed) => Queued::Other(Event::Closed(None)),
            Err(err) => {
                debug!("Sendspin reader ended: {err:#}");
                Queued::Other(Event::Closed(Some(format!("{err:#}"))))
            }
        };
        let ended = matches!(&queued, Queued::Other(Event::Rehandshake(Err(_)) | Event::Closed(_)));
        if tx.send(queued).is_err() || ended { return; }
    });
    Events(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sendspin::ws::{encode_frame, WsRole};
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn a_paused_consumer_keeps_only_one_bounded_payload_then_receives_the_rest_in_order() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (ours, _) = listener.accept().unwrap();
        let events = spawn_pump(ChannelReader::plain_for_tests(ours), "test", Box::new(|_, _| None));
        let limit = crate::sendspin::ws::MAX_MESSAGE_BYTES;
        let writer = std::thread::spawn(move || {
            for tag in [7, 8] {
                peer.write_all(&encode_frame(2, &vec![tag; limit], WsRole::Client)).unwrap();
            }
            peer.write_all(&encode_frame(1, br#"{"type":"n"}"#, WsRole::Client)).unwrap();
            peer.write_all(&encode_frame(8, &[], WsRole::Client)).unwrap();
        });
        assert_eq!(events.0.capacity(), Some(1));
        for tag in [7, 8] {
            match events.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::Binary { data, .. } => assert_eq!(data, vec![tag; limit]),
                other => panic!("expected binary data, received {other:?}"),
            }
        }
        assert!(matches!(events.0.recv_timeout(Duration::from_secs(5)), Ok(Queued::Control { text, .. }) if text.as_ref() == r#"{"type":"n"}"#));
        assert!(matches!(events.recv_timeout(Duration::from_secs(5)), Ok(Event::Closed(None))));
        writer.join().unwrap();
    }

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
        assert_eq!(events.0.capacity(), Some(1));
        // Including the message the blocked reader holds, binary bodies
        // take at most 4 MiB.
        assert!((events.0.capacity().unwrap() + 1) * crate::sendspin::ws::MAX_MESSAGE_BYTES <= 4 * 1024 * 1024);
        // Then everything arrives, in order.
        for i in 0..sent {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(Event::Json { value, .. }) => assert_eq!(value["i"], i),
                other => panic!("message {i}: {other:?}"),
            }
        }
        drop(writer.join().unwrap());
        assert!(matches!(events.recv_timeout(Duration::from_secs(5)), Ok(Event::Closed(_))));
    }
}
