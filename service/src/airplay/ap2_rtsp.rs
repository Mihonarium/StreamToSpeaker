//! AirPlay 2 RTSP client: HomeKit pairing, then an encrypted control
//! channel carrying binary-plist `SETUP` / `RECORD` / `SET_PARAMETER`.
//!
//! Connection lifecycle (mirrors OwnTone's `airplay.c`):
//!
//! ```text
//!   TCP connect to the _airplay._tcp port (usually 7000)
//!   POST /pair-setup  (plaintext, X-Apple-HKP: 4)  ×2   → SessionKeys
//!   ── channel now ChaCha20-Poly1305 encrypted ──
//!   SETUP  rtsp://ip/<sid>  {timingProtocol:NTP, timingPort,…}  → eventPort
//!   SETUP  rtsp://ip/<sid>  {streams:[{type:96, shk, …}]}       → data/control ports
//!   RECORD rtsp://ip/<sid>
//!   SET_PARAMETER … (volume)
//!   TEARDOWN on close
//! ```
//!
//! Request/response framing on the encrypted channel is the HAP block
//! format implemented in [`crate::airplay::ap2_crypto::ChannelCipher`].

use anyhow::{anyhow, bail, Context, Result};
use log::{debug, info, warn};
use plist::Value;
use rand::Rng;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::airplay::ap2_crypto::{ChannelCipher, HapReader, SessionKeys};
use crate::airplay::ap2_health::AnchorFailure;
use crate::airplay::hap_pairing::{
    M4Failure, PairSetupPin, PairVerify, PairingCredentials, StoredPairing, X_APPLE_HKP_PERSISTENT,
};
use crate::airplay::pairing::{TransientPairing, X_APPLE_HKP_VALUE};
use crate::airplay::untrusted_plist;

const USER_AGENT: &str = "AirPlay/665.13.1";

/// RTSP status code AirPlay 2 receivers return when they refuse transient
/// pairing and require PIN (persistent HomeKit) verification — an Apple TV
/// with access control. OwnTone calls this `RTSP_CONNECTION_AUTH_REQUIRED`
/// and switches `pair_type` to `PAIR_CLIENT_HOMEKIT_NORMAL`.
const RTSP_CONNECTION_AUTH_REQUIRED: u16 = 470;

/// How long TEARDOWN waits for its reply.
const TEARDOWN_WAIT: Duration = Duration::from_millis(300);
/// Response header block limit in strict mode; anything larger is a
/// protocol error.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Header block limit otherwise (the long-standing bound).
const LENIENT_MAX_HEADER_BYTES: usize = 1 << 20;
/// Absolute bound on one reply when the timeout applies per read: a peer
/// trickling bytes can't keep a request waiting forever.
const MAX_REPLY_WAIT: Duration = Duration::from_secs(30);
/// Sent-but-unanswered requests tracked for reply attribution.
const PENDING_CAP: usize = 64;
/// Response body limit (a `GET /info` plist is a few KiB).
const MAX_BODY_BYTES: usize = 1 << 20;
/// Late (stale-CSeq) response statuses kept for a caller that stopped
/// waiting, so a `/feedback` reply consumed by a later request still
/// counts.
const LATE_STATUS_CAP: usize = 16;

/// Outcome of an attempted transient pair-setup.
pub enum TransientOutcome {
    /// Paired — the channel is now encrypted; carries the 32-byte audio key.
    Paired([u8; 32]),
    /// The receiver returned 470: it requires one-time PIN pairing. The
    /// caller runs the pin_start → pair_setup_pin ceremony, then reconnects
    /// and pair-verifies.
    NeedsPin,
}

/// Why a `pair-verify` with a stored pairing failed. None of these is
/// grounds for deleting the stored credentials, because no refusal is
/// authenticated: any host the app reaches at the receiver's address can
/// produce the first two, and a relay in the middle can forge the third.
/// Only a new PIN pairing (which replaces them) or the user removes them.
#[derive(Debug, thiserror::Error)]
pub enum PairVerifyError {
    /// No usable answer: the socket failed, timed out or closed, or what
    /// came back wasn't a well-formed RTSP reply — or, after M3, an M4
    /// that isn't a TLV or is neither State 4 nor an error. Says nothing
    /// about the pairing. (A well-formed reply to M1 whose body isn't a
    /// valid M2 is [`NotProven`](PairVerifyError::NotProven).)
    #[error("pair-verify got no usable answer: {0:#}")]
    NoAnswer(#[source] anyhow::Error),
    /// Something answered but never proved it holds the paired accessory's
    /// key: a non-200 reply to M1, or an M2 that is malformed, carries an
    /// error, names another accessory or isn't signed with the stored key.
    /// An impostor, another device at a stale address and the accessory
    /// after a reset to new keys all look like this.
    #[error("pair-verify answered without proving it is the paired accessory: {0:#}")]
    NotProven(#[source] anyhow::Error),
    /// The accessory proved its key (M2's signature matched the stored
    /// one), then refused this controller: a non-200 reply to M3 or an M4
    /// that carries an error — HAP's answer for a controller it no longer
    /// knows, e.g. after the PC was removed on the device. M4 is unsigned,
    /// so a relay in the middle can forge this too.
    #[error("the paired accessory refused this PC's pairing: {0:#}")]
    Refused(#[source] anyhow::Error),
}

/// Sent with plaintext and encrypted requests, including PIN setup. None
/// omits the header again. The receiver reports specify no particular name.
const APPLE_CLIENT_NAME: Option<&str> = Some(crate::PRODUCT_NAME);
/// airplay-cli's buffered anchor on HomePod 27.2. None restores omission.
const BUFFERED_NETWORK_TIME_FLAGS: Option<u64> = Some(0);
/// airplay-cli declares relay support to HomePods. False restores the
/// earlier HomePod session declaration.
const HOMEPOD_SUPPORTS_RELAY: bool = true;
/// Send the discovered stereo pair's tsid in each member's session SETUP.
/// False omits groupUUID, as for a standalone HomePod.
const PAIR_GROUP_UUID: bool = true;
/// Keep saundo's false leader flag on HomePod pairs. True selects tuxplay's
/// declaration when a pair tsid is present.
const PAIR_DECLARES_LEADER: bool = false;

/// Payload codec of a realtime stream: raw big-endian PCM (`ct` 1) or
/// ALAC (`ct` 2), both 44.1 kHz / 16-bit / stereo, 352 frames per packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtimeCodec {
    Pcm,
    Alac,
    AlacEscape,
}

impl RealtimeCodec {
    /// Enabling PCM restores raw samples when every receiver advertises PCM.
    /// Sonos 97.1 lists it but is reported to play only ALAC on this stream.
    const PREFER_ADVERTISED_PCM: bool = false;

    /// The codec for receivers that list these codecs (`cn`: 0 is PCM, 1
    /// ALAC; an empty list says nothing). ALAC wherever every receiver
    /// takes it. A receiver whose list leaves ALAC out refuses it, so
    /// where one does and all of them take PCM, PCM.
    pub fn for_receivers<'a>(codecs: impl Iterator<Item = &'a [u8]>) -> Self {
        let lists: Vec<&[u8]> = codecs.collect();
        let all_take = |codec: u8| lists.iter().all(|cn| cn.is_empty() || cn.contains(&codec));
        if all_take(0) && (Self::PREFER_ADVERTISED_PCM || !all_take(1)) {
            Self::Pcm
        } else if super::alac::UNCOMPRESSED_ALAC {
            Self::AlacEscape
        } else {
            Self::Alac
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RealtimeCodec::Pcm => "PCM",
            RealtimeCodec::Alac => "ALAC",
            RealtimeCodec::AlacEscape => "uncompressed ALAC",
        }
    }

    fn ct(self) -> u64 {
        match self {
            RealtimeCodec::Pcm => 1,
            RealtimeCodec::Alac | RealtimeCodec::AlacEscape => 2,
        }
    }

    /// `audioFormat` bit for 44.1 kHz / 16-bit / stereo.
    fn audio_format(self) -> u64 {
        match self {
            RealtimeCodec::Pcm => 0x800,
            RealtimeCodec::Alac | RealtimeCodec::AlacEscape => 0x40000,
        }
    }
}

/// Outcome of a volume read-back via `GET /info`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InfoVolume {
    Db(f64),
    /// Answered, but without a usable `initialVolume` (never invent one).
    Missing,
    /// The receiver refused `GET /info` with this status.
    Refused(u16),
}

/// State of a pending `GET /info` volume read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InfoPoll {
    Pending,
    Done(InfoVolume),
    /// The reply was consumed by a later request (or never matched).
    Lost,
}

/// Ports the receiver assigned for the audio stream (from the second
/// SETUP response).
#[derive(Debug, Clone, Copy)]
pub struct StreamPorts {
    pub report: StreamReport,
    /// UDP port on the receiver we send audio RTP packets to.
    pub data: u16,
    /// UDP port on the receiver for the control (sync/resend) channel.
    pub control: u16,
}

/// The receiver answered a stream SETUP with a status other than 200: it
/// refused that stream. The error a stream SETUP returns then, so a caller
/// can tell a refusal from no answer or from a 200 that can't be read
/// (`anyhow::Error::downcast_ref`).
#[derive(Debug)]
pub struct StreamSetupRefused {
    /// The stream type asked for (96 realtime, 103 buffered).
    pub stream_type: u64,
    pub status: u16,
    /// The status line's text and what the body said.
    detail: String,
}

impl std::fmt::Display for StreamSetupRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SETUP(stream type {}) → {} {}", self.stream_type, self.status, self.detail)
    }
}

impl std::error::Error for StreamSetupRefused {}

/// airplay-cli's extended Apple peer list. False restores plain SETPEERS.
pub(crate) const EXTENDED_APPLE_PEERS: bool = true;
/// Use the binary plist type already accepted for SETUP. The reports do
/// not give the media type used for SETPEERSX.
const SETPEERSX_CONTENT_TYPE: &str = "application/x-apple-binary-plist";
/// Include each member's returned timingPeerInfo, then our SETUP identity.
/// False sends only the sender entry. Omit unknown peer clock identities.
const INCLUDE_RECEIVER_TIMING_PEERS: bool = true;

/// Ports the receiver returned from the first (timing) SETUP.
#[derive(Debug, Clone)]
pub struct TimingSetup {
    pub(crate) peer: Option<plist::Dictionary>,
    /// TCP event-channel port — must be connected before RECORD.
    pub event_port: u16,
    /// The receiver's NTP timing port (0 if absent / PTP mode).
    pub timing_port: u16,
}

/// A live AirPlay 2 RTSP control connection.
pub struct Ap2Rtsp {
    stream: TcpStream,
    cseq: u32,
    local_ip: IpAddr,
    receiver_ip: IpAddr,
    session_id: u32,
    device_id_mac: String,
    client_instance: String,
    active_remote: String,
    session_uuid: String,
    /// Some receivers supply initialVolume in the opener, others only after pairing.
    initial_volume: Option<f64>,
    /// Default per-request response timeout.
    timeout: Duration,
    /// Outbound cipher / inbound record decoder — None until pairing
    /// completes.
    writer: Option<ChannelCipher>,
    reader: Option<HapReader>,
    /// Event-channel `(writer, reader)` ciphers from the same pairing,
    /// handed to the event-channel thread once.
    event_ciphers: Option<(ChannelCipher, ChannelCipher)>,
    /// Decrypted (or plaintext) response bytes not yet consumed.
    rx_buf: Vec<u8>,
    /// `(CSeq, status)` of responses that arrived after their request
    /// stopped waiting.
    late: VecDeque<(u32, u16)>,
    /// Set when the connection can no longer be trusted: a write failed
    /// partway (an encrypted record can't be retried with a fresh nonce),
    /// a record failed authentication, the peer closed, or a response
    /// carried a CSeq we never sent (strict mode). Every later request
    /// fails fast.
    poisoned: bool,
    /// CSeqs sent and not yet answered, oldest first. RTSP answers in
    /// order, so a reply without a CSeq belongs to the oldest of these —
    /// never to a newer request after an earlier one timed out.
    pending: VecDeque<u32>,
    /// Strict mode (HomePod sessions): duplicate or unparseable framing
    /// headers and chunked replies are protocol errors, an unknown CSeq
    /// poisons the connection, and TEARDOWN waits only briefly. Off,
    /// framing is read leniently as it always was.
    strict: bool,
    /// Absolute bound on waiting for one reply ([`MAX_REPLY_WAIT`]).
    reply_wait_cap: Duration,
    /// True once a TEARDOWN has been sent — makes `teardown` idempotent
    /// and lets Drop skip the duplicate.
    torn_down: bool,
}

impl Ap2Rtsp {
    pub fn connect(
        receiver_ip: IpAddr,
        port: u16,
        local_ip: IpAddr,
        timeout: Duration,
    ) -> Result<Self> {
        let addr = SocketAddr::new(receiver_ip, port);
        let stream = TcpStream::connect_timeout(&addr, timeout)
            .inspect_err(crate::engine::cancel::connect_failed)
            .with_context(|| format!("connecting AirPlay 2 RTSP to {}", addr))?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.set_nodelay(true).ok();

        let mut rng = rand::thread_rng();
        let session_id: u32 = rng.gen();
        let mac: [u8; 6] = rng.gen();
        let device_id_mac = mac
            .iter()
            .map(|b| format!("{:02X}", b))
            .collect::<Vec<_>>()
            .join(":");
        let client_instance = format!("{:016X}", rng.gen::<u64>());
        let active_remote = format!("{}", rng.gen::<u32>());
        let session_uuid = format_uuid(rng.gen());

        Ok(Self {
            stream,
            cseq: 0,
            local_ip,
            receiver_ip,
            session_id,
            device_id_mac,
            client_instance,
            active_remote,
            session_uuid,
            initial_volume: None,
            timeout,
            writer: None,
            reader: None,
            event_ciphers: None,
            rx_buf: Vec::with_capacity(4096),
            late: VecDeque::new(),
            poisoned: false,
            pending: VecDeque::new(),
            strict: false,
            reply_wait_cap: MAX_REPLY_WAIT,
            torn_down: false,
        })
    }

    /// Keep a pair's deviceID on both connections while each keeps its own sessionUUID.
    pub(super) fn use_pair_device_id(&mut self, first: &mut Option<String>) {
        // False gives each member the independently generated deviceID again.
        const SHARED_PAIR_DEVICE_ID: bool = true;
        if SHARED_PAIR_DEVICE_ID {
            self.device_id_mac = first.get_or_insert_with(|| self.device_id_mac.clone()).clone();
        }
    }

    fn session_uri(&self) -> String {
        match self.receiver_ip {
            IpAddr::V4(_) => format!("rtsp://{}/{}", self.local_ip, self.session_id),
            IpAddr::V6(_) => format!("rtsp://[{}]/{}", self.local_ip, self.session_id),
        }
    }

    /// GET /info — the canonical first request of an AirPlay 2 session
    /// (iOS sends it before pairing). The response is a
    /// receiver-capabilities plist. After pairing it can also supply
    /// the receiver's starting volume.
    pub fn get_info(&mut self) -> Result<Option<f64>> {
        let extra = vec![("X-Apple-ProtocolVersion".to_string(), "1".to_string())];
        let resp = self.request("GET", "/info", &extra, None, &[])?;
        if resp.status != 200 {
            bail!("GET /info → {} {}", resp.status, resp.status_text);
        }
        if let Ok(v) = untrusted_plist::parse(&resp.body) {
            if let Some(d) = v.as_dictionary() {
                debug!(
                    "AP2 /info: model={:?} srcvers={:?} ({} keys)",
                    d.get("model").and_then(|v| v.as_string()),
                    d.get("sourceVersion").and_then(|v| v.as_string()),
                    d.len(),
                );
                // Load-bearing diagnostic: the receiver's own codec table.
                // audioFormats[].audioOutputFormats for type-103 entries is
                // the authoritative answer to "does this device play ALAC
                // or only AAC in buffered mode".
                if let Some(formats) = d.get("audioFormats") {
                    info!("AP2 /info audioFormats: {:?}", formats);
                }
                self.initial_volume = initial_volume_db(d);
                return Ok(self.initial_volume);
            }
        }
        Ok(None)
    }

    pub(super) fn starting_volume_db(&mut self) -> Option<f64> {
        self.initial_volume.or_else(|| self.get_info().ok().flatten())
    }

    /// Send `GET /info` on the paired (encrypted) connection without
    /// waiting, to read the receiver's `initialVolume` back; collect the
    /// answer with [`Ap2Rtsp::poll_info_volume`].
    pub fn send_info(&mut self) -> Result<u32> {
        self.send_request("GET", "/info", &[], None, &[])
    }

    /// Wait up to `wait` for the reply to the `GET /info` sent as `cseq`.
    /// `Err` only for transport failures.
    pub fn poll_info_volume(&mut self, cseq: u32, wait: Duration) -> Result<InfoPoll> {
        // Another request already read past it: the body is gone.
        if self.take_late(cseq).is_some() || self.cseq != cseq {
            return Ok(InfoPoll::Lost);
        }
        let Some(resp) = self.await_response(cseq, Instant::now() + wait, false)? else {
            return Ok(InfoPoll::Pending);
        };
        if resp.status != 200 {
            return Ok(InfoPoll::Done(InfoVolume::Refused(resp.status)));
        }
        Ok(InfoPoll::Done(match parse_initial_volume(&resp.body) {
            Some(db) => InfoVolume::Db(db),
            None => InfoVolume::Missing,
        }))
    }

    /// Mark the connection unusable — strict mode only; otherwise the
    /// connection is used as long as the socket allows, as it always was.
    fn poison(&mut self) {
        if self.strict {
            self.poisoned = true;
        }
    }

    /// Turn on strict mode (see the `strict` field).
    pub fn set_strict(&mut self, strict: bool) {
        self.strict = strict;
    }

    /// Take the event-channel ciphers derived during pairing (once).
    pub fn take_event_ciphers(&mut self) -> Option<(ChannelCipher, ChannelCipher)> {
        self.event_ciphers.take()
    }

    /// The event-channel ciphers a pairing would have left, for tests that
    /// bring a session up without pairing.
    #[cfg(test)]
    pub(crate) fn set_event_ciphers(&mut self, ciphers: (ChannelCipher, ChannelCipher)) {
        self.event_ciphers = Some(ciphers);
    }

    fn install_keys(&mut self, keys: &SessionKeys) {
        self.writer = Some(keys.control_writer());
        self.reader = Some(HapReader::new(keys.control_reader()));
        self.event_ciphers = Some(keys.event_ciphers());
    }

    /// FLUSHBUFFERED — flush the buffered stream up to (seq, ts); sent
    /// before TEARDOWN when stopping a buffered session, so the receiver
    /// drops what it holds instead of playing it out. A receiver requires
    /// both `flushUntilSeq` and `flushUntilTS`.
    pub fn flush_buffered(&mut self, until_seq: u32, until_ts: u32) -> Result<()> {
        let mut dict = plist::Dictionary::new();
        dict.insert("flushUntilSeq".into(), Value::Integer((until_seq as u64).into()));
        dict.insert("flushUntilTS".into(), Value::Integer((until_ts as u64).into()));
        let body = to_binary_plist(&Value::Dictionary(dict))?;
        let uri = self.session_uri();
        let resp = self.request("FLUSHBUFFERED", &uri, &[], Some("application/x-apple-binary-plist"), &body)?;
        if resp.status != 200 {
            bail!("FLUSHBUFFERED → {} {}", resp.status, resp.status_text);
        }
        Ok(())
    }

    /// Run HomeKit transient pair-setup. On success the channel becomes
    /// encrypted and the 32-byte audio key is returned for the stream
    /// SETUP `shk`. A 470 on the first request means the receiver refuses
    /// transient pairing and wants PIN verification — reported as
    /// [`TransientOutcome::NeedsPin`] so the caller can run the PIN
    /// ceremony instead of failing hard.
    pub fn pair_setup_transient(&mut self) -> Result<TransientOutcome> {
        let mut pairing = TransientPairing::new();

        let hkp = vec![("X-Apple-HKP".to_string(), X_APPLE_HKP_VALUE.to_string())];

        let m1 = pairing.start();
        let r1 = self.request("POST", "/pair-setup", &hkp, Some("application/octet-stream"), &m1)?;
        if r1.status == RTSP_CONNECTION_AUTH_REQUIRED {
            debug!("AirPlay 2: transient pair-setup got 470 — receiver requires PIN pairing");
            return Ok(TransientOutcome::NeedsPin);
        }
        if r1.status != 200 {
            bail!("pair-setup M1 → {} {}", r1.status, r1.status_text);
        }

        let m3 = pairing.handle_m2(&r1.body).context("pair-setup M2→M3")?;
        let r2 = self.request("POST", "/pair-setup", &hkp, Some("application/octet-stream"), &m3)?;
        if r2.status != 200 {
            bail!("pair-setup M3 → {} {}", r2.status, r2.status_text);
        }

        let keys: SessionKeys = pairing.handle_m4(&r2.body).context("pair-setup M4")?;
        let audio_key = keys.audio_key();
        // From here on, everything is encrypted.
        self.install_keys(&keys);
        debug!("AirPlay 2: transient pairing complete, channel encrypted");
        Ok(TransientOutcome::Paired(audio_key))
    }

    /// POST `/pair-pin-start` (X-Apple-HKP: 3) — ask the receiver to enter
    /// persistent-pairing mode and display a PIN. Sent once, before the PIN
    /// pair-setup; mirrors OwnTone's `AIRPLAY_SEQ_PIN_START`. Plaintext
    /// (pairing hasn't produced keys yet).
    pub fn pin_start(&mut self) -> Result<()> {
        let hkp = vec![("X-Apple-HKP".to_string(), X_APPLE_HKP_PERSISTENT.to_string())];
        let resp = self.request("POST", "/pair-pin-start", &hkp, None, &[])?;
        if resp.status != 200 {
            bail!("/pair-pin-start → {} {}", resp.status, resp.status_text);
        }
        debug!("AirPlay 2: /pair-pin-start accepted — receiver is displaying its PIN");
        Ok(())
    }

    /// Persistent HomeKit pair-setup M1–M6 (X-Apple-HKP: 3) using the
    /// on-screen `pin`, returning the long-term [`PairingCredentials`] to
    /// persist. Unlike transient pairing this exchanges Ed25519 long-term
    /// keys and does **not** encrypt the channel — a later `pair_verify`
    /// (on a fresh connection) derives the session keys. Call `pin_start`
    /// first so the receiver is showing the PIN.
    ///
    /// `controller_id`/`controller_seed_hex` are the install's persistent
    /// pairing identity — reusing them makes a re-pair replace the
    /// accessory's stored record instead of consuming another of its
    /// finite pairing slots.
    pub fn pair_setup_pin(
        &mut self,
        pin: &str,
        controller_id: &str,
        controller_seed_hex: &str,
    ) -> Result<PairingCredentials> {
        let hkp = vec![("X-Apple-HKP".to_string(), X_APPLE_HKP_PERSISTENT.to_string())];
        let mut ps = PairSetupPin::with_identity(pin, controller_id.to_string(), controller_seed_hex)?;

        let m1 = ps.start();
        let r1 = self.request("POST", "/pair-setup", &hkp, Some("application/octet-stream"), &m1)?;
        if r1.status != 200 {
            bail!("PIN pair-setup M1 → {} {}{}", r1.status, r1.status_text, describe_error_body(&r1.body));
        }
        let m3 = ps.handle_m2(&r1.body).context("PIN pair-setup M2→M3")?;
        let r2 = self.request("POST", "/pair-setup", &hkp, Some("application/octet-stream"), &m3)?;
        if r2.status != 200 {
            bail!("PIN pair-setup M3 → {} {}{}", r2.status, r2.status_text, describe_error_body(&r2.body));
        }
        let m5 = ps.handle_m4(&r2.body).context("PIN pair-setup M4→M5 (wrong PIN?)")?;
        let r3 = self.request("POST", "/pair-setup", &hkp, Some("application/octet-stream"), &m5)?;
        if r3.status != 200 {
            bail!("PIN pair-setup M5 → {} {}{}", r3.status, r3.status_text, describe_error_body(&r3.body));
        }
        let creds = ps.handle_m6(&r3.body).context("PIN pair-setup M6")?;
        debug!("AirPlay 2: PIN pair-setup complete — stored long-term credentials");
        Ok(creds)
    }

    /// HomeKit pair-verify M1–M4 (X-Apple-HKP: 3) from a stored pairing.
    /// On success the channel becomes encrypted (like transient pairing)
    /// and the 32-byte audio key is returned. The session key is the
    /// X25519 shared secret run through the same derivation as transient
    /// (OwnTone's `session_cipher_setup`).
    ///
    /// The error says how far the exchange got (see [`PairVerifyError`]);
    /// none of its cases proves the stored credentials are stale.
    pub fn pair_verify(
        &mut self,
        pairing: &StoredPairing,
    ) -> std::result::Result<[u8; 32], PairVerifyError> {
        use PairVerifyError::{NoAnswer, NotProven, Refused};
        let hkp = vec![("X-Apple-HKP".to_string(), X_APPLE_HKP_PERSISTENT.to_string())];
        let mut pv = PairVerify::new(pairing.clone());

        let m1 = pv.start();
        let r1 = self
            .request("POST", "/pair-verify", &hkp, Some("application/octet-stream"), &m1)
            .map_err(NoAnswer)?;
        if r1.status != 200 {
            return Err(NotProven(anyhow!(
                "pair-verify M1 → {} {}{}",
                r1.status,
                r1.status_text,
                describe_error_body(&r1.body)
            )));
        }
        let m3 = pv.handle_m2(&r1.body).context("pair-verify M2").map_err(NotProven)?;
        // From here on the peer has proved it holds the paired accessory's
        // key, for this exchange.
        let r2 = self
            .request("POST", "/pair-verify", &hkp, Some("application/octet-stream"), &m3)
            .map_err(NoAnswer)?;
        if r2.status != 200 {
            return Err(Refused(anyhow!(
                "pair-verify M3 → {} {}{}",
                r2.status,
                r2.status_text,
                describe_error_body(&r2.body)
            )));
        }
        let mut shared = pv.finish(&r2.body).map_err(|f| match f {
            M4Failure::Refused(e) => Refused(e.context("pair-verify M4")),
            M4Failure::Unreadable(e) => NoAnswer(e.context("pair-verify M4")),
        })?;
        let keys = SessionKeys::from_shared(&shared);
        // The shared secret is the IKM for every session key — wipe our
        // stack copy once the (zeroize-on-Drop) SessionKeys are derived.
        {
            use zeroize::Zeroize;
            shared.zeroize();
        }
        let audio_key = keys.audio_key();
        self.install_keys(&keys);
        debug!("AirPlay 2: pair-verify complete, channel encrypted");
        Ok(audio_key)
    }

    /// First SETUP — declare the timing protocol and our timing port,
    /// learn the receiver's event + timing ports. NTP timing (the classic
    /// RAOP timing packets) is what OwnTone shipped for AirPlay 2 for
    /// years — it's the known-working combination with Sonos.
    pub fn setup_timing_ntp(&mut self, timing_port: u16, homepod: bool, group: Option<&str>) -> Result<TimingSetup> {
        let mut dict = plist::Dictionary::new();
        dict.insert("deviceID".into(), self.device_id_mac.clone().into());
        dict.insert("sessionUUID".into(), self.session_uuid.clone().into());
        dict.insert("timingProtocol".into(), "NTP".into());
        dict.insert("timingPort".into(), Value::Integer((timing_port as u64).into()));
        if homepod { homepod_group_fields(&mut dict, group); }
        let body = to_binary_plist(&Value::Dictionary(dict))?;

        let uri = self.session_uri();
        let resp = self.request("SETUP", &uri, &[], Some("application/x-apple-binary-plist"), &body)?;
        if resp.status != 200 {
            bail!("SETUP(timing) → {} {}", resp.status, resp.status_text);
        }
        Ok(parse_timing_setup(&resp.body))
    }

    /// First SETUP, PTP variant — declare IEEE-1588 timing and advertise
    /// **our own clock** as the timing peer: in AirPlay 2 the sender is the
    /// PTP grandmaster and the receiver follows it (see
    /// [`crate::airplay::ap2_ptp`]). `clock_id` is the u64 clock identity
    /// our PTP master serves; `clock_uuid` is its UUID string. The peer
    /// dict shape mirrors OwnTone's `payload_make_setup_session` PTP
    /// variant: ID (UUID), ClockID (int64), DeviceType, Addresses,
    /// SupportsClockPortMatchingOverride — plus a `timingPeerList` copy.
    pub fn setup_timing_ptp(&mut self, clock_id: u64, clock_uuid: &str, homepod: bool, group: Option<&str>) -> Result<TimingSetup> {
        let peer = timing_peer(self.local_ip, clock_uuid, clock_id);
        let mut dict = plist::Dictionary::new();
        dict.insert("deviceID".into(), self.device_id_mac.clone().into());
        dict.insert("sessionUUID".into(), self.session_uuid.clone().into());
        dict.insert("timingProtocol".into(), "PTP".into());
        dict.insert("timingPeerInfo".into(), Value::Dictionary(peer.clone()));
        dict.insert(
            "timingPeerList".into(),
            Value::Array(vec![Value::Dictionary(peer)]),
        );
        if homepod { homepod_group_fields(&mut dict, group); }
        let body = to_binary_plist(&Value::Dictionary(dict))?;

        let uri = self.session_uri();
        let resp = self.request("SETUP", &uri, &[], Some("application/x-apple-binary-plist"), &body)?;
        if resp.status != 200 {
            bail!("SETUP(timing/PTP) → {} {}", resp.status, resp.status_text);
        }
        Ok(parse_timing_setup(&resp.body))
    }

    /// First SETUP for the HomePod realtime profile: the PTP session dict
    /// plus the multi-select keys iOS sends (`isMultiSelectAirPlay`,
    /// `groupContainsGroupLeader`, `senderSupportsRelay`) and our name /
    /// `macAddress`. Used for single HomePods and each stereo-pair member.
    pub fn setup_timing_ptp_homepod(&mut self, clock_id: u64, clock_uuid: &str, sender_name: &str, group: Option<&str>) -> Result<TimingSetup> {
        let dict = homepod_session_dict(
            &self.device_id_mac,
            &self.session_uuid,
            sender_name,
            clock_id,
            clock_uuid,
            self.local_ip,
            group,
        );
        let body = to_binary_plist(&Value::Dictionary(dict))?;
        let uri = self.session_uri();
        let resp = self.request("SETUP", &uri, &[], Some("application/x-apple-binary-plist"), &body)?;
        if resp.status != 200 {
            bail!("SETUP(session/PTP) → {} {}{}", resp.status, resp.status_text, describe_error_body(&resp.body));
        }
        Ok(parse_timing_setup(&resp.body))
    }

    /// Second SETUP for the HomePod realtime profile: type 96 with the
    /// latency window **pinned** (`latencyMin` = `latencyMax` = the
    /// requested latency in samples), so the receiver plays at exactly
    /// that delay. `ct`/`audio_format` pick PCM or ALAC;
    /// `streamConnectionID` identifies this member's stream. Returns the ports and
    /// what the receiver reported about its latency.
    pub fn setup_stream_pinned(
        &mut self,
        audio_key: &[u8; 32],
        control_port: u16,
        codec: RealtimeCodec,
        latency_samples: u32,
        connection_id: u32,
    ) -> Result<(StreamPorts, StreamReport)> {
        let stream = pinned_stream_dict(audio_key, control_port, codec, latency_samples, connection_id);
        let mut dict = plist::Dictionary::new();
        dict.insert("streams".into(), Value::Array(vec![Value::Dictionary(stream)]));
        let body = to_binary_plist(&Value::Dictionary(dict))?;
        let uri = self.session_uri();
        let resp = self.request("SETUP", &uri, &[], Some("application/x-apple-binary-plist"), &body)?;
        if resp.status != 200 {
            bail!(
                "SETUP(stream, realtime {}) → {} {}{}",
                codec.label(),
                resp.status,
                resp.status_text,
                describe_error_body(&resp.body)
            );
        }
        let ports = parse_stream_ports(&resp.body)?;
        Ok((ports, ports.report))
    }

    pub(super) fn flush(&mut self, seq: u16, rtptime: u32) -> Result<()> {
        let uri = self.session_uri();
        let headers = [("RTP-Info".to_string(), format!("seq={seq};rtptime={rtptime}"))];
        let resp = self.request("FLUSH", &uri, &headers, None, &[])?;
        if resp.status != 200 { warn!("AP2 FLUSH → {} {}", resp.status, resp.status_text); }
        Ok(())
    }

    /// Legacy HomePod startup RECORD or FLUSH naming the first RTP packet.
    pub(super) fn request_at_first_packet(&mut self, method: &str, seq: u16, rtptime: u32) -> Result<()> {
        let uri = self.session_uri();
        let headers = [
            ("Range".to_string(), "npt=0-".to_string()),
            ("RTP-Info".to_string(), format!("seq={};rtptime={}", seq, rtptime)),
        ];
        let resp = self.request(method, &uri, &headers, None, &[])?;
        if resp.status != 200 {
            bail!("{} → {} {}", method, resp.status, resp.status_text);
        }
        Ok(())
    }

    /// SETPEERS — hand the receiver the full PTP peer address list (ours
    /// + its own) so it knows who to clock against. Required by some
    /// HomePod firmwares before they'll honour PTP timing.
    pub fn set_peers(&mut self, peers: &[IpAddr]) -> Result<()> {
        let arr: Vec<Value> = peers.iter().map(|ip| Value::String(ip.to_string())).collect();
        let body = to_binary_plist(&Value::Array(arr))?;
        let uri = self.session_uri();
        let resp = self.request("SETPEERS", &uri, &[], Some("application/x-apple-binary-plist"), &body)?;
        if resp.status != 200 {
            bail!("SETPEERS → {} {}", resp.status, resp.status_text);
        }
        Ok(())
    }

    pub(crate) fn set_apple_peers(&mut self, addresses: &[IpAddr], receiver_peers: &[plist::Dictionary],
        ours: plist::Dictionary) -> Result<()> {
        if !EXTENDED_APPLE_PEERS { return self.set_peers(addresses); }
        let mut peers = Vec::new();
        if INCLUDE_RECEIVER_TIMING_PEERS {
            peers.extend(receiver_peers.iter().cloned().map(Value::Dictionary));
        }
        peers.push(Value::Dictionary(ours));
        let body = to_binary_plist(&Value::Array(peers))?;
        let uri = self.session_uri();
        let resp = self.request("SETPEERSX", &uri, &[], Some(SETPEERSX_CONTENT_TYPE), &body)?;
        if resp.status != 200 { bail!("SETPEERSX → {} {}", resp.status, resp.status_text); }
        Ok(())
    }

    /// Second SETUP — declare the realtime (type 96, UDP) audio stream in
    /// `codec` (`ct` and `audioFormat` to match) and ship the 32-byte
    /// `shk`. Returns data + control ports.
    pub fn setup_stream(
        &mut self,
        audio_key: &[u8; 32],
        control_port: u16,
        anchor_latency: u32,
        codec: RealtimeCodec,
    ) -> Result<StreamPorts> {
        self.setup_stream_typed(audio_key, control_port, 0x60, codec.ct(), 352, codec.audio_format(), anchor_latency)
    }

    /// Second SETUP, buffered variant — type 103 over TCP, the stream kind
    /// modern iOS senders use (feature bit 40). The session offers AAC-LC
    /// only (ct 4, spf 1024, audioFormat 0x400000 — what iOS sends): no
    /// Apple sender sends buffered ALAC at 44.1 kHz, and no receiver is
    /// known to play it.
    /// Playback is anchored via SETRATEANCHORTIME instead of control-port
    /// sync packets. The returned `data` port is **TCP**.
    pub fn setup_stream_buffered(
        &mut self,
        audio_key: &[u8; 32],
        control_port: u16,
        ct: u64,
        spf: u64,
        audio_format: u64,
        anchor_latency: u32,
    ) -> Result<StreamPorts> {
        self.setup_stream_typed(audio_key, control_port, 0x67, ct, spf, audio_format, anchor_latency)
    }

    fn setup_stream_typed(
        &mut self,
        audio_key: &[u8; 32],
        control_port: u16,
        stream_type: u64,
        ct: u64,
        spf: u64,
        audio_format: u64,
        anchor_latency: u32,
    ) -> Result<StreamPorts> {
        let mut stream = plist::Dictionary::new();
        stream.insert("audioFormat".into(), Value::Integer(audio_format.into()));
        stream.insert("audioMode".into(), "default".into());
        stream.insert("controlPort".into(), Value::Integer((control_port as u64).into()));
        stream.insert("ct".into(), Value::Integer(ct.into()));
        stream.insert("isMedia".into(), Value::Boolean(true));
        // iOS advertises 11025..88200 (0.25-2 s). Widen the window to
        // include the anchor we will actually send in sync packets, so a
        // receiver that clamps to the declared range can't quietly pin a
        // low-latency anchor back to 250 ms (or a deep one to 2 s).
        let latency_min = anchor_latency.min(11025) as u64;
        let latency_max = anchor_latency.max(88200) as u64;
        stream.insert("latencyMax".into(), Value::Integer(latency_max.into()));
        stream.insert("latencyMin".into(), Value::Integer(latency_min.into()));
        stream.insert("shk".into(), Value::Data(audio_key.to_vec()));
        stream.insert("spf".into(), Value::Integer(spf.into()));
        stream.insert("sr".into(), Value::Integer(44100u64.into()));
        stream.insert("type".into(), Value::Integer(stream_type.into()));
        stream.insert("supportsDynamicStreamID".into(), Value::Boolean(false));
        stream.insert("streamConnectionID".into(), Value::Integer((self.session_id as u64).into()));

        let mut dict = plist::Dictionary::new();
        dict.insert("streams".into(), Value::Array(vec![Value::Dictionary(stream)]));
        let body = to_binary_plist(&Value::Dictionary(dict))?;

        let uri = self.session_uri();
        let resp = self.request("SETUP", &uri, &[], Some("application/x-apple-binary-plist"), &body)?;
        if resp.status != 200 {
            return Err(StreamSetupRefused {
                stream_type,
                status: resp.status,
                detail: format!("{}{}", resp.status_text, describe_error_body(&resp.body)),
            }
            .into());
        }
        parse_stream_ports(&resp.body)
    }

    /// SETRATEANCHORTIME — anchor the buffered stream: "RTP timestamp
    /// `rtp_time` plays at `network_ns` on the timeline `timeline_id`"
    /// (our PTP grandmaster clock). `rate` 1 = play, 0 = pause. Field
    /// semantics verified against shairport-sync's handler: `networkTimeFrac`
    /// is a 64-bit binary fraction of a second.
    /// `Ok(Err(..))`: the receiver answered and refused; `Err`: no usable
    /// answer.
    pub fn set_rate_anchor_time(
        &mut self,
        rate: u64,
        rtp_time: u32,
        network_ns: u64,
        timeline_id: u64,
    ) -> Result<std::result::Result<(), AnchorFailure>> {
        let (secs, frac) = network_time_parts(network_ns);
        debug!(
            "AP2 SETRATEANCHORTIME: rate={} rtpTime={} secs={} frac={:#018x} timeline={:#018x}",
            rate, rtp_time, secs, frac, timeline_id
        );
        let mut dict = plist::Dictionary::new();
        dict.insert("rate".into(), Value::Integer(rate.into()));
        if let Some(flags) = BUFFERED_NETWORK_TIME_FLAGS {
            dict.insert("networkTimeFlags".into(), flags.into());
        }
        dict.insert("rtpTime".into(), Value::Integer((rtp_time as u64).into()));
        dict.insert("networkTimeSecs".into(), Value::Integer(secs.into()));
        dict.insert("networkTimeFrac".into(), Value::Integer(frac.into()));
        // Same signed cast as the SETUP `ClockID`, so both references to
        // our timeline are byte-identical on the wire (the id has bit 63
        // cleared, so the cast is lossless). Real-world receivers disagree
        // on this key's name — shairport-sync reads `networkTimeTimelineID`,
        // goplay2 reads `networkTimeId` — so send both; plist consumers
        // ignore keys they don't read.
        dict.insert("networkTimeTimelineID".into(), Value::Integer((timeline_id as i64).into()));
        dict.insert("networkTimeId".into(), Value::Integer((timeline_id as i64).into()));
        let body = to_binary_plist(&Value::Dictionary(dict))?;
        let uri = self.session_uri();
        let resp = self.request("SETRATEANCHORTIME", &uri, &[], Some("application/x-apple-binary-plist"), &body)?;
        if resp.status != 200 {
            return Ok(Err(AnchorFailure::Refused {
                status: resp.status,
                detail: format!(
                    "SETRATEANCHORTIME → {} {}{}",
                    resp.status,
                    resp.status_text,
                    describe_error_body(&resp.body)
                ),
            }));
        }
        Ok(Ok(()))
    }

    /// Send `POST /feedback` — the ~2 s keepalive iOS senders emit — without
    /// waiting for the reply. Returns its CSeq for [`Ap2Rtsp::poll_status`],
    /// so a slow receiver never blocks the connection (volume traffic
    /// shares it) and the request is never re-sent while one is
    /// outstanding.
    pub fn send_feedback(&mut self) -> Result<u32> {
        self.send_request("POST", "/feedback", &[], None, &[])
    }

    /// `POST /feedback`, waiting for the reply like any other request.
    pub fn feedback_status(&mut self) -> Result<u16> {
        Ok(self.request("POST", "/feedback", &[], None, &[])?.status)
    }

    /// Wait up to `wait` for the status of the request sent with `cseq`.
    /// `Ok(None)` = not answered yet. A reply that a later request already
    /// read past (it arrived late) is still reported here.
    pub fn poll_status(&mut self, cseq: u32, wait: Duration) -> Result<Option<u16>> {
        if let Some(st) = self.take_late(cseq) {
            return Ok(Some(st));
        }
        let newest = self.cseq;
        let got = self.await_response(newest, Instant::now() + wait, false)?;
        if newest == cseq {
            return Ok(got.map(|r| r.status));
        }
        if let Some(r) = got {
            self.remember_late(newest, r.status);
        }
        Ok(self.take_late(cseq))
    }

    /// RECORD — flip the receiver to playback. Empty body (matches iOS).
    pub fn record(&mut self) -> Result<()> {
        let uri = self.session_uri();
        let resp = self.request("RECORD", &uri, &[], None, &[])?;
        if resp.status != 200 {
            bail!("RECORD → {} {}", resp.status, resp.status_text);
        }
        Ok(())
    }

    /// SET_PARAMETER volume. RAOP dB semantics: -30.0 … 0.0, -144 = mute.
    pub fn set_volume(&mut self, db: f32) -> Result<()> {
        let body = format!("volume: {:.6}\r\n", db).into_bytes();
        let uri = self.session_uri();
        let resp = self.request("SET_PARAMETER", &uri, &[], Some("text/parameters"), &body)?;
        if resp.status != 200 {
            bail!("SET_PARAMETER(volume) → {} {}", resp.status, resp.status_text);
        }
        Ok(())
    }

    /// TEARDOWN — best-effort close. Idempotent. The request always goes
    /// out (receivers otherwise hold a half-open session); the reply is
    /// waited for only briefly so stopping never stalls on a dead peer.
    pub fn teardown(&mut self) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;
        let uri = self.session_uri();
        let wait = if self.strict { TEARDOWN_WAIT } else { self.timeout };
        // Sent even on a connection marked unusable: a receiver left with a
        // half-open session refuses new connections for a while.
        self.poisoned = false;
        if let Ok(cseq) = self.send_request("TEARDOWN", &uri, &[], None, &[]) {
            let _ = self.await_response(cseq, Instant::now() + wait, !self.strict);
        }
    }

    // -------------------------------------------------------------------
    // Request / response plumbing
    // -------------------------------------------------------------------

    fn request(
        &mut self,
        method: &str,
        uri: &str,
        extra: &[(String, String)],
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<Resp> {
        let cseq = self.send_request(method, uri, extra, content_type, body)?;
        // Strict: one deadline for the whole reply. Otherwise the timeout
        // applies per read, as it always has.
        match self.await_response(cseq, Instant::now() + self.timeout, !self.strict)? {
            Some(resp) => Ok(resp),
            // The connection stays usable: if the reply turns up later, the
            // next request skips it by CSeq instead of taking it as its own.
            None => bail!("AP2 RTSP: {} {} timed out after {:?}", method, uri, self.timeout),
        }
    }

    fn send_request(
        &mut self,
        method: &str,
        uri: &str,
        extra: &[(String, String)],
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<u32> {
        if self.poisoned {
            bail!("AP2 RTSP: connection unusable after an earlier failure");
        }
        self.cseq += 1;
        let mut req = String::new();
        req.push_str(&format!("{} {} RTSP/1.0\r\n", method, uri));
        req.push_str(&format!("CSeq: {}\r\n", self.cseq));
        req.push_str(&format!("User-Agent: {}\r\n", USER_AGENT));
        if let Some(name) = APPLE_CLIENT_NAME {
            req.push_str(&format!("X-Apple-Client-Name: {name}\r\n"));
        }
        req.push_str(&format!("Client-Instance: {}\r\n", self.client_instance));
        req.push_str(&format!("DACP-ID: {}\r\n", self.client_instance));
        req.push_str(&format!("Active-Remote: {}\r\n", self.active_remote));
        if let Some(ct) = content_type {
            req.push_str(&format!("Content-Type: {}\r\n", ct));
        }
        for (k, v) in extra {
            req.push_str(&format!("{}: {}\r\n", k, v));
        }
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        req.push_str("\r\n");

        let mut raw = req.into_bytes();
        raw.extend_from_slice(body);

        debug!("AP2 RTSP > {} {} (CSeq={}, body={}B, enc={})", method, uri, self.cseq, body.len(), self.writer.is_some());

        let res = match self.writer.as_mut() {
            Some(w) => {
                let framed = w.encrypt(&raw);
                self.stream.write_all(&framed)
            }
            None => self.stream.write_all(&raw),
        }
        .and_then(|_| self.stream.flush());
        if let Err(e) = res {
            self.poison();
            return Err(e.into());
        }
        if self.pending.len() >= PENDING_CAP {
            self.pending.pop_front();
        }
        self.pending.push_back(self.cseq);
        Ok(self.cseq)
    }

    /// Read until the response to `cseq` is complete or `deadline` passes
    /// (`Ok(None)`). Responses to earlier requests are skipped and their
    /// status remembered; a response to a request we never sent poisons
    /// the connection.
    fn await_response(&mut self, cseq: u32, mut deadline: Instant, per_read: bool) -> Result<Option<Resp>> {
        let hard_deadline = Instant::now() + self.reply_wait_cap;
        loop {
            let parsed = parse_response(&mut self.rx_buf, self.strict);
            if matches!(parsed, Ok(Some(_))) {
                crate::engine::cancel::speaker_answered();
            }
            match parsed {
                Err(e) => {
                    self.poison();
                    return Err(e);
                }
                Ok(Some(resp)) if !self.strict => {
                    // Lenient: CSeq values are not trusted (receivers may
                    // echo a constant). A reply is only skipped when it
                    // names — or, lacking a CSeq, falls to — an earlier
                    // request that timed out and is still unanswered.
                    let earlier = match resp.cseq {
                        Some(c) => Some(c).filter(|c| *c != cseq && self.pending.contains(c)),
                        None => self.pending.front().copied().filter(|p| *p != cseq),
                    };
                    if let Some(c) = earlier {
                        self.pending.retain(|p| *p != c);
                        debug!("AP2 RTSP: skipping late response to CSeq {} ({})", c, resp.status);
                        self.remember_late(c, resp.status);
                        continue;
                    }
                    self.pending.retain(|p| *p != cseq);
                    debug!("AP2 RTSP < {} {} ({}B body)", resp.status, resp.status_text, resp.body.len());
                    return Ok(Some(resp));
                }
                Ok(Some(resp)) => {
                    // No CSeq: replies come in order, so it answers the
                    // oldest request still waiting.
                    let c = resp.cseq.or_else(|| self.pending.front().copied()).unwrap_or(cseq);
                    if let Some(i) = self.pending.iter().position(|p| *p == c) {
                        self.pending.remove(i);
                    }
                    if c < cseq {
                        debug!("AP2 RTSP: skipping late response CSeq {} ({})", c, resp.status);
                        self.remember_late(c, resp.status);
                        continue;
                    }
                    if c > cseq && self.strict {
                        self.poison();
                        bail!("AP2 RTSP protocol error: response CSeq {} while awaiting {}", c, cseq);
                    }
                    self.pending.retain(|p| *p != cseq);
                    debug!("AP2 RTSP < {} {} ({}B body)", resp.status, resp.status_text, resp.body.len());
                    return Ok(Some(resp));
                }
                Ok(None) => {}
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            if self.fill(deadline - now)? && per_read {
                deadline = (Instant::now() + self.timeout).min(hard_deadline);
            }
        }
    }

    /// Read whatever arrives within `wait` into `rx_buf` (decrypting
    /// complete records on the encrypted channel). A timeout is not an
    /// error; partial records stay buffered in the decoder. Returns whether
    /// any bytes arrived.
    fn fill(&mut self, wait: Duration) -> Result<bool> {
        self.stream
            .set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
        let mut tmp = [0u8; 4096];
        let n = match self.stream.read(&mut tmp) {
            Ok(0) => {
                self.poison();
                bail!("AP2 RTSP: connection closed");
            }
            Ok(n) => n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Ok(false);
            }
            Err(e) => {
                self.poison();
                return Err(e.into());
            }
        };
        match self.reader.as_mut() {
            Some(r) => match r.push(&tmp[..n]) {
                Ok(plain) => self.rx_buf.extend_from_slice(&plain),
                Err(e) => {
                    self.poison();
                    bail!("AP2 RTSP: {}", e);
                }
            },
            None => self.rx_buf.extend_from_slice(&tmp[..n]),
        }
        Ok(true)
    }

    fn remember_late(&mut self, cseq: u32, status: u16) {
        if self.late.len() >= LATE_STATUS_CAP {
            self.late.pop_front();
        }
        self.late.push_back((cseq, status));
    }

    fn take_late(&mut self, cseq: u32) -> Option<u16> {
        let i = self.late.iter().position(|(c, _)| *c == cseq)?;
        self.late.remove(i).map(|(_, st)| st)
    }
}

impl Drop for Ap2Rtsp {
    /// A session abandoned mid-bring-up (e.g. a SETUP timed out and `?`
    /// unwound) must still TEARDOWN: AirPlay receivers hold the half-open
    /// session for tens of seconds otherwise, and every retry in that
    /// window times out at pairing. Only fires after pairing established
    /// the encrypted channel — before that there's no session to tear
    /// down — and is a no-op when teardown was already sent.
    fn drop(&mut self) {
        if self.writer.is_some() {
            self.teardown();
        }
    }
}

struct Resp {
    status: u16,
    status_text: String,
    cseq: Option<u32>,
    body: Vec<u8>,
}

/// Take one complete RTSP/HTTP response off the front of `buf`, or
/// `Ok(None)` if it isn't complete yet. A Content-Length over 1 MiB is
/// always rejected, so a hostile peer can't make the buffer grow without
/// bound. In `strict` mode so are headers over 16 KiB, chunked transfer,
/// duplicate or unparseable framing headers (`CSeq`, `Content-Length`);
/// otherwise those are read leniently (last value wins, unparseable =
/// absent).
fn parse_response(buf: &mut Vec<u8>, strict: bool) -> Result<Option<Resp>> {
    let header_limit = if strict { MAX_HEADER_BYTES } else { LENIENT_MAX_HEADER_BYTES };
    let Some(header_end) = find_subsequence(buf, b"\r\n\r\n") else {
        if buf.len() > header_limit {
            bail!("AP2 RTSP response headers too large");
        }
        return Ok(None);
    };
    if header_end > header_limit {
        bail!("AP2 RTSP response headers too large");
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let status_line = lines.next().ok_or_else(|| anyhow!("empty RTSP status line"))?;
    let (status, status_text) = parse_status_line(status_line)?;
    let mut content_length: Option<usize> = None;
    let mut cseq: Option<u32> = None;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "content-length" if strict => {
                if content_length.is_some() {
                    bail!("AP2 RTSP response has duplicate Content-Length");
                }
                content_length = Some(v.parse().context("parsing Content-Length")?);
            }
            "content-length" => content_length = v.parse().ok(),
            "cseq" if strict => {
                if cseq.is_some() {
                    bail!("AP2 RTSP response has duplicate CSeq");
                }
                cseq = Some(v.parse().context("parsing CSeq")?);
            }
            "cseq" => cseq = v.parse().ok(),
            "transfer-encoding" if strict && v.eq_ignore_ascii_case("chunked") => {
                bail!("AP2 RTSP chunked responses are not supported");
            }
            _ => {}
        }
    }
    let body_start = header_end + 4;
    let body_end = body_end(body_start, content_length.unwrap_or(0))?;
    if buf.len() < body_end {
        return Ok(None);
    }
    let body = buf[body_start..body_end].to_vec();
    buf.drain(..body_end);
    Ok(Some(Resp { status, status_text, cseq, body }))
}

/// `initialVolume` (dB) from a `GET /info` plist — a real or an integer.
/// Values that aren't finite or lie above 0 dB are rejected as `None`.
pub(super) fn parse_initial_volume(body: &[u8]) -> Option<f64> {
    let v = untrusted_plist::parse(body).ok()?;
    initial_volume_db(v.as_dictionary()?)
}

fn initial_volume_db(d: &plist::Dictionary) -> Option<f64> {
    let raw = d.get("initialVolume")?;
    let db = raw
        .as_real()
        .or_else(|| raw.as_signed_integer().map(|i| i as f64))?;
    (db.is_finite() && db <= 0.0).then_some(db)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn to_binary_plist(value: &Value) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, value).context("serialising binary plist")?;
    Ok(buf)
}

/// Pull the receiver's `eventPort` (+ optional `timingPort`) out of the
/// first SETUP response. The receiver withholds its RECORD response until
/// the sender opens a TCP event channel to the event port, so that one is
/// mandatory for AirPlay 2; the timing port is where the receiver expects
/// our NTP-mode timing traffic to originate.
fn parse_timing_setup(body: &[u8]) -> TimingSetup {
    let parsed = untrusted_plist::parse(body).ok();
    let port = |key: &str| -> u16 {
        parsed
            .as_ref()
            .and_then(|v| v.as_dictionary()?.get(key)?.as_unsigned_integer())
            .map(|p| p as u16)
            .unwrap_or(0)
    };
    TimingSetup {
        peer: parsed.as_ref().and_then(|v| {
            let p = v.as_dictionary()?.get("timingPeerInfo")?.as_dictionary()?;
            // Copy only timing fields, including the identity the receiver
            // actually reported. Other SETUP reply data is private to it.
            let mut peer = plist::Dictionary::new();
            let addresses = p.get("Addresses")?.as_array()?;
            if addresses.is_empty() || addresses.iter().any(|v| v.as_string().is_none()) { return None; }
            peer.insert("Addresses".into(), Value::Array(addresses.clone()));
            peer.insert("ID".into(), p.get("ID")?.as_string()?.into());
            let clock = p.get("ClockID")?;
            if clock.as_signed_integer().is_none() && clock.as_unsigned_integer().is_none() { return None; }
            peer.insert("ClockID".into(), clock.clone());
            peer.insert("DeviceType".into(), p.get("DeviceType").and_then(Value::as_unsigned_integer).unwrap_or(0).into());
            let matching = p.get("SupportsClockPortMatchingOverride").and_then(Value::as_boolean).unwrap_or(false);
            peer.insert("SupportsClockPortMatchingOverride".into(), matching.into());
            Some(peer)
        }),
        event_port: port("eventPort"),
        timing_port: port("timingPort"),
    }
}

fn homepod_group_fields(dict: &mut plist::Dictionary, group: Option<&str>) {
    dict.insert("senderSupportsRelay".into(), HOMEPOD_SUPPORTS_RELAY.into());
    if let Some(tsid) = group.filter(|_| PAIR_GROUP_UUID) {
        dict.insert("groupUUID".into(), tsid.into());
    }
}

pub(crate) fn timing_peer(address: IpAddr, id: &str, clock_id: u64) -> plist::Dictionary {
    let mut peer = plist::Dictionary::new();
    peer.insert("Addresses".into(), Value::Array(vec![Value::String(address.to_string())]));
    peer.insert("ClockID".into(), Value::Integer((clock_id as i64).into()));
    peer.insert("DeviceType".into(), Value::Integer(0u64.into()));
    peer.insert("ID".into(), id.to_string().into());
    peer.insert("SupportsClockPortMatchingOverride".into(), Value::Boolean(false));

    peer
}

/// The HomePod-profile SETUP(session) body.
fn homepod_session_dict(
    device_id: &str,
    session_uuid: &str,
    sender_name: &str,
    clock_id: u64,
    clock_uuid: &str,
    local_ip: IpAddr,
    group: Option<&str>,
) -> plist::Dictionary {
    let peer = timing_peer(local_ip, clock_uuid, clock_id);

    let mut dict = plist::Dictionary::new();
    dict.insert("deviceID".into(), device_id.to_string().into());
    dict.insert("macAddress".into(), device_id.to_string().into());
    dict.insert("name".into(), sender_name.to_string().into());
    dict.insert("sessionUUID".into(), session_uuid.to_string().into());
    dict.insert("timingProtocol".into(), "PTP".into());
    dict.insert("isMultiSelectAirPlay".into(), Value::Boolean(true));
    dict.insert("groupContainsGroupLeader".into(), (group.is_some() && PAIR_DECLARES_LEADER).into());
    homepod_group_fields(&mut dict, group);
    dict.insert("timingPeerInfo".into(), Value::Dictionary(peer.clone()));
    dict.insert("timingPeerList".into(), Value::Array(vec![Value::Dictionary(peer)]));
    dict
}

/// The HomePod-profile realtime stream dict (latency window pinned).
fn pinned_stream_dict(
    audio_key: &[u8; 32],
    control_port: u16,
    codec: RealtimeCodec,
    latency_samples: u32,
    connection_id: u32,
) -> plist::Dictionary {
    let mut stream = plist::Dictionary::new();
    stream.insert("type".into(), Value::Integer(0x60u64.into()));
    stream.insert("ct".into(), Value::Integer(codec.ct().into()));
    stream.insert("audioFormat".into(), Value::Integer(codec.audio_format().into()));
    stream.insert("spf".into(), Value::Integer(352u64.into()));
    stream.insert("sr".into(), Value::Integer(44100u64.into()));
    stream.insert("audioMode".into(), "default".into());
    stream.insert("isMedia".into(), Value::Boolean(true));
    stream.insert("supportsDynamicStreamID".into(), Value::Boolean(false));
    stream.insert("streamConnectionID".into(), Value::Integer((connection_id as u64).into()));
    stream.insert("controlPort".into(), Value::Integer((control_port as u64).into()));
    stream.insert("shk".into(), Value::Data(audio_key.to_vec()));
    stream.insert("latencyMin".into(), Value::Integer((latency_samples as u64).into()));
    stream.insert("latencyMax".into(), Value::Integer((latency_samples as u64).into()));
    stream
}

/// `streams[0].latencyMin` from a SETUP(stream) response, when it is a
/// plausible receiver latency (1 sample .. 10 s).
fn parse_stream_latency_min(body: &[u8]) -> Option<u32> {
    let val = untrusted_plist::parse(body).ok()?;
    let s0 = val.as_dictionary()?.get("streams")?.as_array()?.first()?.as_dictionary()?;
    let v = s0.get("latencyMin")?.as_unsigned_integer()?;
    (1..=10 * 44_100).contains(&v).then_some(v as u32)
}

/// The largest stated need believed, ms: the most a HomePod is asked for.
const ARRIVAL_TO_RENDER_MAX_MS: u64 = 2000;

/// `arrivalToRenderLatencyMs` from a SETUP(stream) response: what the
/// receiver needs between a packet's arrival and its playing, ms, in
/// `streams[0]` or else at the top of the reply, when it is a whole number
/// from 1 ms to [`ARRIVAL_TO_RENDER_MAX_MS`] (a real is rounded up).
fn parse_arrival_to_render_ms(body: &[u8]) -> Option<u32> {
    const KEY: &str = "arrivalToRenderLatencyMs";
    let val = untrusted_plist::parse(body).ok()?;
    let top = val.as_dictionary()?;
    let s0 = top.get("streams").and_then(|v| v.as_array()).and_then(|a| a.first()).and_then(|v| v.as_dictionary());
    let v = s0.and_then(|s| s.get(KEY)).or_else(|| top.get(KEY))?;
    let ms = match v {
        plist::Value::Integer(i) => i.as_unsigned()?,
        plist::Value::Real(r) if r.is_finite() && *r > 0.0 => r.ceil() as u64,
        _ => return None,
    };
    (1..=ARRIVAL_TO_RENDER_MAX_MS).contains(&ms).then_some(ms as u32)
}

/// What a receiver said about its latency in its reply to a stream SETUP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamReport {
    /// Its own `latencyMin`, in samples (see [`parse_stream_latency_min`]).
    pub latency_min: Option<u32>,
    /// What it needs between a packet's arrival and its playing, ms (see
    /// [`parse_arrival_to_render_ms`]).
    pub arrival_to_render_ms: Option<u32>,
}

/// Pull `streams[0].dataPort` and `.controlPort` out of a SETUP response.
fn parse_stream_ports(body: &[u8]) -> Result<StreamPorts> {
    let val = untrusted_plist::parse(body).context("parsing SETUP(stream) plist response")?;
    let dict = val.as_dictionary().ok_or_else(|| anyhow!("SETUP response not a dict"))?;
    let streams = dict
        .get("streams")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("SETUP response missing streams[]"))?;
    let s0 = streams
        .first()
        .and_then(|v| v.as_dictionary())
        .ok_or_else(|| anyhow!("SETUP response streams[0] missing"))?;
    let data = s0
        .get("dataPort")
        .and_then(|v| v.as_unsigned_integer())
        .ok_or_else(|| anyhow!("SETUP response missing dataPort"))? as u16;
    // Some receivers echo controlPort; fall back to data if absent.
    let control = s0
        .get("controlPort")
        .and_then(|v| v.as_unsigned_integer())
        .map(|p| p as u16)
        .unwrap_or(data);
    Ok(StreamPorts { data, control, report: StreamReport { latency_min: parse_stream_latency_min(body), arrival_to_render_ms: parse_arrival_to_render_ms(body) } })
}

/// Render a non-200 response body for error messages: receivers often
/// return a plist explaining the refusal. Falls back to a short hex dump.
fn describe_error_body(body: &[u8]) -> String {
    if body.is_empty() {
        return String::new();
    }
    if let Ok(v) = untrusted_plist::parse(body) {
        return format!(" (body: {:?})", v);
    }
    let n = body.len().min(64);
    let hex: String = body[..n].iter().map(|b| format!("{:02x}", b)).collect();
    format!(" (body {}B: {}{})", body.len(), hex, if body.len() > n { "…" } else { "" })
}

/// Split a nanosecond timeline value into SETRATEANCHORTIME's
/// (`networkTimeSecs`, `networkTimeFrac`) pair — frac is a 64-bit binary
/// fraction of a second (shairport-sync consumes it as such).
fn network_time_parts(ns: u64) -> (u64, u64) {
    let secs = ns / 1_000_000_000;
    let rem = ns % 1_000_000_000;
    let frac = (((rem as u128) << 64) / 1_000_000_000) as u64;
    (secs, frac)
}

/// End offset of a response body that starts at `body_start`, refusing
/// bodies over `MAX_BODY_BYTES`.
fn body_end(body_start: usize, content_length: usize) -> Result<usize> {
    if content_length > MAX_BODY_BYTES {
        bail!("AP2 RTSP response body too large ({} bytes)", content_length);
    }
    body_start
        .checked_add(content_length)
        .ok_or_else(|| anyhow!("AP2 RTSP response body length overflows"))
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_status_line(line: &str) -> Result<(u16, String)> {
    // "RTSP/1.0 200 OK"
    let mut parts = line.splitn(3, ' ');
    let _proto = parts.next();
    let code = parts
        .next()
        .ok_or_else(|| anyhow!("status line missing code"))?
        .parse::<u16>()
        .context("parsing status code")?;
    let text = parts.next().unwrap_or("").to_string();
    Ok((code, text))
}

fn format_uuid(bytes: [u8; 16]) -> String {
    let h: Vec<String> = bytes.iter().map(|b| format!("{:02X}", b)).collect();
    format!(
        "{}{}{}{}-{}{}-{}{}-{}{}-{}{}{}{}{}{}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7], h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::test_peers::{self, read_request, reply, stored_pairing, Peer, M4};
    use crate::airplay::untrusted_plist::samples::{
        info_answer, nested_arrays_binary, nested_arrays_xml, on_small_stack, setup_session_answer,
        setup_stream_answer,
    };

    #[test]
    fn apple_tv_requires_client_name_for_pin_and_paired_requests() {
        use crate::airplay::test_peers::read_request_headers;
        use std::io::{BufReader, Cursor, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut r = BufReader::new(sock.try_clone().unwrap());
            let mut w = sock;
            let has_name = |headers: &[(String, String)]| headers.iter().any(|(k,v)| k == "x-apple-client-name" && v == crate::PRODUCT_NAME);
            let (line, cseq, headers, _) = read_request_headers(&mut r).unwrap();
            assert!(line.starts_with("POST /pair-pin-start "));
            reply(&mut w, cseq, if has_name(&headers) { "200 OK" } else { "400 Bad Request" }, &[]);
            let keys = SessionKeys::from_shared(&[17; 64]);
            let mut decrypt = HapReader::new(keys.control_writer());
            let mut encrypt = keys.control_reader();
            for method in ["RECORD", "TEARDOWN"] {
                let mut len = [0; 2];
                r.read_exact(&mut len).unwrap();
                let mut frame = vec![0; 2 + u16::from_le_bytes(len) as usize + 16];
                frame[..2].copy_from_slice(&len);
                r.read_exact(&mut frame[2..]).unwrap();
                let plain = decrypt.push(&frame).unwrap();
                let (line, cseq, headers, _) = read_request_headers(&mut Cursor::new(plain)).unwrap();
                assert_eq!(line.split_whitespace().next(), Some(method));
                assert!(has_name(&headers));
                w.write_all(&encrypt.encrypt(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n").as_bytes())).unwrap();
            }
        });
        let mut conn = Ap2Rtsp::connect(addr.ip(), addr.port(), addr.ip(), Duration::from_secs(2)).unwrap();
        conn.pin_start().unwrap();
        conn.install_keys(&SessionKeys::from_shared(&[17; 64]));
        conn.record().unwrap();
        conn.teardown();
        peer.join().unwrap();
    }

    /// Full-size `/info` and SETUP answers give the fields the session
    /// reads from them.
    #[test]
    fn realistic_answers_are_read() {
        let info = to_binary_plist(&info_answer()).unwrap();
        assert_eq!(parse_initial_volume(&info), Some(-18.5));
        let t = parse_timing_setup(&to_binary_plist(&setup_session_answer()).unwrap());
        assert_eq!((t.event_port, t.timing_port), (50123, 50124));
        let stream = to_binary_plist(&setup_stream_answer()).unwrap();
        let ports = parse_stream_ports(&stream).unwrap();
        assert_eq!((ports.data, ports.control), (50200, 50201));
        assert_eq!(parse_stream_latency_min(&stream), Some(11025));
    }

    /// Every parser of a receiver's plist answer takes its usual
    /// parse-failure path on a deeply nested body, even on a small stack.
    #[test]
    fn deeply_nested_answers_are_refused_not_fatal() {
        for body in [nested_arrays_binary(100_000), nested_arrays_xml(100_000)] {
            on_small_stack(move || {
                assert_eq!(parse_initial_volume(&body), None);
                let t = parse_timing_setup(&body);
                assert_eq!((t.event_port, t.timing_port), (0, 0));
                assert_eq!(parse_stream_latency_min(&body), None);
                assert!(parse_stream_ports(&body).is_err());
                let shown = describe_error_body(&body);
                assert!(shown.starts_with(&format!(" (body {}B: ", body.len())), "{shown}");
            });
        }
    }

    /// `GET /info` (sent before pairing) answered with a deeply nested
    /// plist: `get_info` skips it, as it skips any answer it can't read
    /// (it only logs a few fields from it), and returns Ok, so the session
    /// carries on.
    #[test]
    fn get_info_survives_a_deeply_nested_answer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = nested_arrays_binary(100_000);
        assert!(body.len() <= MAX_BODY_BYTES);
        let peer = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut r = std::io::BufReader::new(sock.try_clone().unwrap());
            let mut w = sock;
            let (_, cseq, _) = read_request(&mut r).unwrap();
            reply(&mut w, cseq, "200 OK", &body);
        });
        let answered = on_small_stack(move || {
            let ip: IpAddr = "127.0.0.1".parse().unwrap();
            let mut c = Ap2Rtsp::connect(ip, port, ip, Duration::from_secs(5)).unwrap();
            c.get_info().is_ok()
        });
        assert!(answered);
        peer.join().unwrap();
    }

    /// Run a pair-verify from the stored pairing against `peer`; returns
    /// the outcome and the requests the peer saw.
    fn verify_against(peer: Peer) -> (std::result::Result<[u8; 32], PairVerifyError>, Vec<String>) {
        let (port, seen) = test_peers::spawn(peer);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut c = Ap2Rtsp::connect(ip, port, ip, Duration::from_millis(500)).unwrap();
        let res = c.pair_verify(&stored_pairing());
        drop(c);
        (res, seen.join().unwrap())
    }

    fn kind(res: &std::result::Result<[u8; 32], PairVerifyError>) -> &'static str {
        match res {
            Ok(_) => "ok",
            Err(PairVerifyError::NoAnswer(_)) => "no answer",
            Err(PairVerifyError::NotProven(_)) => "not proven",
            Err(PairVerifyError::Refused(_)) => "refused",
        }
    }

    /// Each way a pair-verify can end lands in the case that says how far
    /// the peer got — and only a peer holding the paired accessory's key
    /// gets past "not proven".
    #[test]
    fn pair_verify_outcomes_say_how_far_the_peer_got() {
        for (what, peer, want) in [
            ("400 to M1", Peer::StatusAtM1("400 Bad Request"), "not proven"),
            ("470 to M1", Peer::StatusAtM1("470 Connection Authorization Required"), "not proven"),
            ("503 to M1", Peer::StatusAtM1("503 Service Unavailable"), "not proven"),
            ("200 with junk", Peer::GarbageAtM1, "not proven"),
            ("M2 with an error", Peer::ErrorTlvAtM1(7), "not proven"),
            ("impostor's own key", Peer::Impostor, "not proven"),
            ("another device", Peer::OtherDevice, "not proven"),
            ("unreadable reply", Peer::RawAtM1(b"garbage\r\n\r\n"), "no answer"),
            ("closed at M1", Peer::CloseAtM1, "no answer"),
            ("silent at M1", Peer::SilentAtM1, "no answer"),
            ("forgot this PC (M4 error 2)", Peer::Genuine(M4::Error(2)), "refused"),
            ("non-200 to M3", Peer::Genuine(M4::Status("470 Connection Authorization Required")), "refused"),
            ("unreadable M4", Peer::Genuine(M4::Junk), "no answer"),
            ("M4 neither State 4 nor an error", Peer::Genuine(M4::WrongState), "no answer"),
            ("genuine", Peer::Genuine(M4::Accept), "ok"),
        ] {
            let (res, seen) = verify_against(peer);
            assert_eq!(kind(&res), want, "{what}: {res:?}");
            assert!(seen[0].starts_with("POST /pair-verify"), "{what}: {seen:?}");
        }
    }

    /// A relay that passes the real accessory's M2 through and forges the
    /// M4 refusal is indistinguishable from a real refusal — which is why
    /// no refusal deletes the stored pairing.
    #[test]
    fn a_relay_can_forge_a_refusal() {
        let (upstream, real) = test_peers::spawn(Peer::Genuine(M4::Accept));
        let (res, _) = verify_against(Peer::RelayForgingM4 { upstream });
        assert_eq!(kind(&res), "refused", "{res:?}");
        let real_saw = real.join().unwrap();
        assert_eq!(real_saw.len(), 1, "the real accessory saw M1 only: {real_saw:?}");
    }

    #[test]
    fn binary_plist_setup_stream_roundtrips() {
        // Build a stream dict like setup_stream and re-parse the ports
        // from a synthetic response to validate plist read/write wiring.
        let mut s0 = plist::Dictionary::new();
        s0.insert("dataPort".into(), Value::Integer(6010u64.into()));
        s0.insert("controlPort".into(), Value::Integer(6011u64.into()));
        s0.insert("type".into(), Value::Integer(0x60u64.into()));
        let mut dict = plist::Dictionary::new();
        dict.insert("streams".into(), Value::Array(vec![Value::Dictionary(s0)]));
        let body = to_binary_plist(&Value::Dictionary(dict)).unwrap();

        let ports = parse_stream_ports(&body).unwrap();
        assert_eq!(ports.data, 6010);
        assert_eq!(ports.control, 6011);
    }

    #[test]
    fn body_end_caps_and_never_overflows() {
        assert_eq!(body_end(40, 0).unwrap(), 40);
        assert_eq!(body_end(40, 300).unwrap(), 340);
        assert_eq!(body_end(40, MAX_BODY_BYTES).unwrap(), 40 + MAX_BODY_BYTES);
        assert!(body_end(40, MAX_BODY_BYTES + 1).is_err());
        assert!(body_end(40, usize::MAX).is_err());
        assert!(body_end(usize::MAX, 1).is_err());
    }

    #[test]
    fn parse_response_waits_for_body_and_keeps_surplus() {
        let mut buf = b"RTSP/1.0 200 OK\r\nCSeq: 4\r\nContent-Length: 3\r\n\r\nab".to_vec();
        assert!(parse_response(&mut buf, true).unwrap().is_none());
        buf.extend_from_slice(b"cRTSP/1.0 503 Busy\r\nCSeq: 5\r\n\r\n");
        let r = parse_response(&mut buf, true).unwrap().unwrap();
        assert_eq!((r.status, r.cseq, r.body.as_slice()), (200, Some(4), &b"abc"[..]));
        let r = parse_response(&mut buf, true).unwrap().unwrap();
        assert_eq!((r.status, r.cseq), (503, Some(5)));
        assert!(buf.is_empty());
    }

    #[test]
    fn parse_response_rejects_ambiguous_framing() {
        for bad in [
            &b"RTSP/1.0 200 OK\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n"[..],
            b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nCSeq: 2\r\n\r\n",
            b"RTSP/1.0 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"RTSP/1.0 200 OK\r\nContent-Length: 99999999\r\n\r\n",
        ] {
            assert!(parse_response(&mut bad.to_vec(), true).is_err());
        }
        let mut huge = vec![b'x'; MAX_HEADER_BYTES + 1];
        assert!(parse_response(&mut huge, true).is_err());
    }

    /// A reply without CSeq that arrives after its request timed out is
    /// attributed to that request, not to the next one.
    #[test]
    fn late_reply_without_cseq_is_not_paired_with_next_request() {
        use std::io::BufRead;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(sock.try_clone().unwrap());
            let mut out = sock;
            let read_request = |r: &mut std::io::BufReader<TcpStream>| loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            };
            read_request(&mut reader);
            std::thread::sleep(Duration::from_millis(400));
            out.write_all(b"RTSP/1.0 201 Late\r\n\r\n").unwrap();
            read_request(&mut reader);
            out.write_all(b"RTSP/1.0 202 Second\r\n\r\n").unwrap();
        });
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut c = Ap2Rtsp::connect(ip, port, ip, Duration::from_millis(200)).unwrap();
        assert!(c.request("OPTIONS", "*", &[], None, &[]).is_err());
        std::thread::sleep(Duration::from_millis(400));
        c.timeout = Duration::from_secs(2);
        let r = c.request("OPTIONS", "*", &[], None, &[]).unwrap();
        assert_eq!(r.status, 202);
        assert_eq!(c.take_late(1), Some(201));
        server.join().unwrap();
    }

    /// Outside strict mode a receiver echoing a constant CSeq keeps
    /// working, and a parse failure doesn't block TEARDOWN.
    #[test]
    fn lenient_mode_ignores_cseq_values() {
        use std::io::BufRead;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(sock.try_clone().unwrap());
            let mut out = sock;
            let mut methods = Vec::new();
            for reply in [
                &b"RTSP/1.0 200 OK\r\nCSeq: 0\r\n\r\n"[..],
                b"RTSP/1.0 204 OK\r\nCSeq: 0\r\n\r\n",
                b"garbage\r\n\r\n",
            ] {
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                methods.push(first.split(' ').next().unwrap().to_string());
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                out.write_all(reply).unwrap();
            }
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            methods.push(first.split(' ').next().unwrap().to_string());
            methods
        });
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut c = Ap2Rtsp::connect(ip, port, ip, Duration::from_secs(2)).unwrap();
        assert_eq!(c.request("OPTIONS", "*", &[], None, &[]).unwrap().status, 200);
        assert_eq!(c.request("OPTIONS", "*", &[], None, &[]).unwrap().status, 204);
        assert!(c.request("OPTIONS", "*", &[], None, &[]).is_err());
        c.teardown();
        assert_eq!(server.join().unwrap().last().map(String::as_str), Some("TEARDOWN"));
    }

    #[test]
    fn oversized_or_wrapping_content_length_is_rejected_in_both_modes() {
        for strict in [false, true] {
            for cl in [(MAX_BODY_BYTES + 1).to_string(), usize::MAX.to_string()] {
                let mut buf = format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {cl}\r\n\r\nxx").into_bytes();
                assert!(parse_response(&mut buf, strict).is_err(), "strict={strict} cl={cl}");
            }
            let mut ok = format!("RTSP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", MAX_BODY_BYTES).into_bytes();
            assert!(parse_response(&mut ok, strict).unwrap().is_none()); // waits for the body
        }
    }

    /// A peer that keeps trickling bytes can't hold a request past the
    /// absolute bound even though each read resets the per-read timeout.
    #[test]
    fn trickling_reply_hits_the_absolute_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_t = stop.clone();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.write_all(b"RTSP/1.0 200 OK\r\nContent-Length: 100000\r\n\r\n");
            while !stop_t.load(std::sync::atomic::Ordering::Acquire) {
                if sock.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut c = Ap2Rtsp::connect(ip, port, ip, Duration::from_millis(200)).unwrap();
        c.reply_wait_cap = Duration::from_millis(600);
        let started = Instant::now();
        assert!(c.request("OPTIONS", "*", &[], None, &[]).is_err());
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(500) && took < Duration::from_secs(3), "{took:?}");
        stop.store(true, std::sync::atomic::Ordering::Release);
        server.join().unwrap();
    }

    #[test]
    fn lenient_parsing_tolerates_odd_framing() {
        let mut buf = b"RTSP/1.0 200 OK\r\nCSeq: x\r\nContent-Length: ?\r\n\r\n".to_vec();
        let r = parse_response(&mut buf, false).unwrap().unwrap();
        assert_eq!((r.status, r.cseq, r.body.len()), (200, None, 0));
        let mut buf = b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nCSeq: 2\r\nContent-Length: 1\r\n\r\nz".to_vec();
        let r = parse_response(&mut buf, false).unwrap().unwrap();
        assert_eq!((r.cseq, r.body.as_slice()), (Some(2), &b"z"[..]));
        assert!(parse_response(&mut vec![b'x'; MAX_HEADER_BYTES + 1], false).unwrap().is_none());
    }

    #[test]
    fn initial_volume_real_integer_missing() {
        let body = |v: Option<Value>| {
            let mut d = plist::Dictionary::new();
            if let Some(v) = v {
                d.insert("initialVolume".into(), v);
            }
            to_binary_plist(&Value::Dictionary(d)).unwrap()
        };
        assert_eq!(parse_initial_volume(&body(Some(Value::Real(-12.5)))), Some(-12.5));
        assert_eq!(parse_initial_volume(&body(Some(Value::Integer((-30i64).into())))), Some(-30.0));
        assert_eq!(parse_initial_volume(&body(None)), None);
        assert_eq!(parse_initial_volume(&body(Some(Value::Real(3.0)))), None);
        assert_eq!(parse_initial_volume(b"garbage"), None);
    }

    #[test]
    fn pinned_stream_dict_pins_latency_window() {
        let d = pinned_stream_dict(&[1u8; 32], 6001, RealtimeCodec::Pcm, 8820, 0xABCD);
        let int = |k: &str| d.get(k).and_then(|v| v.as_unsigned_integer());
        assert_eq!(int("type"), Some(0x60));
        assert_eq!(int("ct"), Some(1));
        assert_eq!(int("audioFormat"), Some(0x800));
        assert_eq!(int("spf"), Some(352));
        assert_eq!(int("latencyMin"), Some(8820));
        assert_eq!(int("latencyMax"), Some(8820));
        assert_eq!(int("streamConnectionID"), Some(0xABCD));
        assert_eq!(int("controlPort"), Some(6001));
        let a = pinned_stream_dict(&[1u8; 32], 6001, RealtimeCodec::Alac, 8820, 1);
        assert_eq!(a.get("audioFormat").and_then(|v| v.as_unsigned_integer()), Some(0x40000));
    }

    /// What the receivers list decides the codec. ALAC wherever all of them
    /// take it, as ever (also where they list PCM beside it); PCM where one
    /// of them leaves ALAC out of its list and all of them take PCM.
    #[test]
    fn receivers_that_list_no_alac_get_pcm_and_all_others_alac() {
        let alac = if super::super::alac::UNCOMPRESSED_ALAC { RealtimeCodec::AlacEscape } else { RealtimeCodec::Alac };
        let choice = |lists: &[&[u8]]| RealtimeCodec::for_receivers(lists.iter().copied());
        let with_alac: [&[u8]; 5] = [&[], &[1], &[0, 1], &[0, 1, 2, 3], &[1, 2]];
        for cn in with_alac {
            assert_eq!(choice(&[cn]), alac, "cn={cn:?}");
            assert_eq!(choice(&[cn, cn]), alac, "a pair, each cn={cn:?}");
        }
        let without_alac: [&[u8]; 3] = [&[0], &[0, 2], &[0, 2, 3]];
        for cn in without_alac {
            assert_eq!(choice(&[cn]), RealtimeCodec::Pcm, "cn={cn:?}");
            assert_eq!(choice(&[cn, cn]), RealtimeCodec::Pcm, "a pair, each cn={cn:?}");
            // The other of a pair takes PCM too, or says nothing.
            assert_eq!(choice(&[cn, &[0, 1]]), RealtimeCodec::Pcm, "a pair, cn={cn:?} and cn=[0, 1]");
            assert_eq!(choice(&[&[], cn]), RealtimeCodec::Pcm, "a pair, no cn and cn={cn:?}");
            // No codec that both take: nothing changes.
            assert_eq!(choice(&[cn, &[1]]), alac, "a pair, cn={cn:?} and cn=[1]");
        }
        // PCM is not listed either: nothing changes.
        assert_eq!(choice(&[&[2, 3]]), alac);
    }

    #[test]
    fn homepod_session_dict_has_multiselect_keys() {
        let d = homepod_session_dict("AA:BB", "UUID", "Sender", 42, "CLOCK", "10.0.0.2".parse().unwrap(), None);
        assert_eq!(d.get("isMultiSelectAirPlay").and_then(|v| v.as_boolean()), Some(true));
        assert_eq!(d.get("groupContainsGroupLeader").and_then(|v| v.as_boolean()), Some(false));
        assert_eq!(d.get("senderSupportsRelay").and_then(|v| v.as_boolean()), Some(true));
        assert_eq!(d.get("timingProtocol").and_then(|v| v.as_string()), Some("PTP"));
        let peers = d.get("timingPeerList").and_then(|v| v.as_array()).unwrap();
        assert_eq!(peers.len(), 1);
        let p = peers[0].as_dictionary().unwrap();
        assert_eq!(p.get("ClockID").and_then(|v| v.as_signed_integer()), Some(42));
        assert!(d.get("groupUUID").is_none());
    }

    #[test]
    fn stream_latency_min_is_range_checked() {
        let body = |v: u64| {
            let mut s0 = plist::Dictionary::new();
            s0.insert("dataPort".into(), Value::Integer(1u64.into()));
            s0.insert("latencyMin".into(), Value::Integer(v.into()));
            let mut d = plist::Dictionary::new();
            d.insert("streams".into(), Value::Array(vec![Value::Dictionary(s0)]));
            to_binary_plist(&Value::Dictionary(d)).unwrap()
        };
        assert_eq!(parse_stream_latency_min(&body(11025)), Some(11025));
        assert_eq!(parse_stream_latency_min(&body(0)), None);
        assert_eq!(parse_stream_latency_min(&body(10 * 44_100 + 1)), None);
    }

    /// A stream SETUP reply's `arrivalToRenderLatencyMs` is read from
    /// `streams[0]`, else from the top of the reply, as a whole number of
    /// ms (a real rounded up) from 1 ms to 2 s; anything else says nothing.
    #[test]
    fn arrival_to_render_is_read_and_range_checked() {
        let body = |in_stream: bool, v: Option<Value>| {
            let mut s0 = plist::Dictionary::new();
            s0.insert("dataPort".into(), Value::Integer(1u64.into()));
            let mut d = plist::Dictionary::new();
            if let Some(v) = v {
                if in_stream {
                    s0.insert("arrivalToRenderLatencyMs".into(), v);
                } else {
                    d.insert("arrivalToRenderLatencyMs".into(), v);
                }
            }
            d.insert("streams".into(), Value::Array(vec![Value::Dictionary(s0)]));
            to_binary_plist(&Value::Dictionary(d)).unwrap()
        };
        let int = |v: u64| Some(Value::Integer(v.into()));
        assert_eq!(parse_arrival_to_render_ms(&body(true, int(69))), Some(69));
        assert_eq!(parse_arrival_to_render_ms(&body(false, int(85))), Some(85));
        assert_eq!(parse_arrival_to_render_ms(&body(true, Some(Value::Real(84.2)))), Some(85));
        assert_eq!(parse_arrival_to_render_ms(&body(true, int(2000))), Some(2000));
        for nothing in [int(0), int(2001), Some(Value::Real(-3.0)), Some(Value::String("69".into())), None] {
            assert_eq!(parse_arrival_to_render_ms(&body(true, nothing.clone())), None, "{nothing:?}");
        }
        assert_eq!(parse_arrival_to_render_ms(b"not a property list"), None);
    }

    /// The HomePod profile's stream SETUP brings back what the receiver
    /// says about its latency: its own `latencyMin` and what it needs
    /// between a packet's arrival and its playing.
    #[test]
    fn the_pinned_stream_setup_returns_what_the_receiver_reports() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let receiver = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut r = std::io::BufReader::new(sock.try_clone().unwrap());
            let mut w = sock;
            let (line, cseq, body) = read_request(&mut r).unwrap();
            let mut s0 = plist::Dictionary::new();
            s0.insert("dataPort".into(), Value::Integer(6010u64.into()));
            s0.insert("controlPort".into(), Value::Integer(6011u64.into()));
            s0.insert("latencyMin".into(), Value::Integer(11025u64.into()));
            s0.insert("arrivalToRenderLatencyMs".into(), Value::Integer(69u64.into()));
            let mut d = plist::Dictionary::new();
            d.insert("streams".into(), Value::Array(vec![Value::Dictionary(s0)]));
            reply(&mut w, cseq, "200 OK", &to_binary_plist(&Value::Dictionary(d)).unwrap());
            (line, body)
        });
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut rtsp = Ap2Rtsp::connect(ip, port, ip, Duration::from_secs(5)).unwrap();
        let (ports, report) = rtsp.setup_stream_pinned(&[0u8; 32], 50_000, RealtimeCodec::Pcm, 8820, 7).unwrap();
        let (line, body) = receiver.join().unwrap();
        assert!(line.starts_with("SETUP"), "{line}");
        // What was asked: the pinned window at the delay asked for.
        let asked = plist::Value::from_reader(std::io::Cursor::new(body)).unwrap();
        let s0 = asked.as_dictionary().unwrap()["streams"].as_array().unwrap()[0].as_dictionary().unwrap().clone();
        assert_eq!(s0.get("latencyMin").and_then(|v| v.as_unsigned_integer()), Some(8820));
        assert_eq!((ports.data, ports.control), (6010, 6011));
        assert_eq!(report, StreamReport { latency_min: Some(11025), arrival_to_render_ms: Some(69) });
    }

    #[test]
    fn status_line_parsing() {
        assert_eq!(parse_status_line("RTSP/1.0 200 OK").unwrap(), (200, "OK".to_string()));
        assert_eq!(parse_status_line("RTSP/1.0 403 Forbidden").unwrap().0, 403);
    }

    #[test]
    fn uuid_format_is_canonical() {
        let u = format_uuid([0x01; 16]);
        assert_eq!(u, "01010101-0101-0101-0101-010101010101");
    }

    #[test]
    fn describe_error_body_shapes() {
        // Decorates every pairing failure message the user acts on.
        assert_eq!(describe_error_body(&[]), "");
        // A plist body renders as a debug dump.
        let mut dict = plist::Dictionary::new();
        dict.insert("errorCode".into(), Value::Integer((-42i64).into()));
        let body = to_binary_plist(&Value::Dictionary(dict)).unwrap();
        let s = describe_error_body(&body);
        assert!(s.contains("body:"), "got: {}", s);
        assert!(s.contains("errorCode"), "got: {}", s);
        // Garbage falls back to a truncated hex dump.
        let s = describe_error_body(&[0xAB; 100]);
        assert!(s.contains("100B"), "got: {}", s);
        assert!(s.contains(&"ab".repeat(64)), "got: {}", s);
        assert!(s.ends_with("…)"), "got: {}", s);
    }

    #[test]
    fn network_time_parts_is_binary_fraction_of_second() {
        assert_eq!(network_time_parts(0), (0, 0));
        let (s, f) = network_time_parts(1_500_000_000);
        assert_eq!(s, 1);
        // 0.5 s → 0x8000_0000_0000_0000 (allow rounding slack in low bits).
        assert!((f as i128 - 0x8000_0000_0000_0000u64 as i128).abs() < 1_000_000_000);
        let (s2, f2) = network_time_parts(2_000_000_000);
        assert_eq!((s2, f2), (2, 0));
    }
}
