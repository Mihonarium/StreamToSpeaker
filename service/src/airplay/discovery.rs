//! mDNS-based discovery of AirPlay receivers.
//!
//! AirPlay devices advertise (up to) two Bonjour services:
//!
//!   * `_raop._tcp.local.` — the classic **R**emote **A**udio **O**utput
//!     **P**rotocol (AirPlay 1) audio endpoint. Service name is
//!     `<MAC>@<FriendlyName>`. Carries the `et`/`cn`/`sr`/… TXT keys.
//!   * `_airplay._tcp.local.` — the AirPlay **2** endpoint. Service name
//!     is just `<FriendlyName>`; the MAC lives in the `deviceid` TXT key.
//!     Carries the 64-bit `features`/`ft` flag word, `pk` (the device's
//!     Ed25519 HomeKit public key), `model`, `srcvers`, etc.
//!
//! A modern receiver (HomePod, Apple TV, AirPort Express, Sonos in AP2
//! mode) advertises **both**. We browse both service types and correlate
//! records by MAC so a single [`AirPlayRenderer`] carries everything we
//! need to decide *how* to talk to it:
//!
//!   * **Legacy RAOP** — for devices that accept the unencrypted (`et=0`)
//!     or Apple-RSA (`et=1`) AirPlay-1 flow. Handled by `rtsp.rs`/`rtp.rs`.
//!   * **AirPlay 2 / HomeKit** — for HomePod and AP2-only receivers that
//!     require HomeKit pairing + ChaCha20-Poly1305. Handled by the
//!     `pairing` / `ap2` path.
//!
//! ## RAOP TXT keys (`_raop._tcp`)
//!
//! | Key | Meaning                                              |
//! |-----|------------------------------------------------------|
//! | `cn`      | Comma-separated codecs: 0=PCM 1=ALAC 2=AAC 3=AAC-ELD; absent = ALAC (every RAOP receiver plays it) |
//! | `et`      | Comma-separated encryption types: 0=none 1=RSA (AirPort Express key) 3=FairPlay 4=MFi-SAP (third-party MFi devices) 5=FairPlay SAPv2.5; absent = none |
//! | `tp`      | Transports: `UDP`, `TCP`; one without UDP is unsupported here |
//! | `md`      | Metadata it takes: 0=track text 1=artwork 2=progress |
//! | `vn`      | RSA version (3 = the published Apple key)       |
//! | `pw`      | Password protected                              |
//! | `ek`      | Expects an encryption key (classic AirPort Express) |
//! | `am`      | Apple model, e.g. `AirPort4,107`                |
//! | `vs`, `ov`, `fv` | AirPlay version, OS version, firmware version (see [`AirPlayRenderer::firmware`]) |
//!
//! `et` decides the encryption: plaintext when 0 is offered, and for MFi
//! receivers (`et` lists 4, with or without 0) after `/auth-setup`, as
//! OwnTone and libraop do; RSA for classic AirPort Express (see
//! [`AirPlayRenderer::prefers_rsa_encryption`]); never FairPlay, so a
//! receiver offering only 3 and/or 5 is unsupported.
//!
//! ## AirPlay 2 TXT keys (`_airplay._tcp`)
//!
//! | Key | Meaning                                                  |
//! |-----|----------------------------------------------------------|
//! | `deviceid`  | MAC address `AA:BB:CC:DD:EE:FF` — our correlation key |
//! | `features`/`ft` | 64-bit capability bitfield (see [`features`])     |
//! | `flags`     | status flags                                         |
//! | `pk`        | device HomeKit Ed25519 public key (hex)              |
//! | `model`     | e.g. `AudioAccessory5,1` (HomePod), `AppleTV6,2`     |
//! | `srcvers`   | AirPlay source version, e.g. `366.0`                 |
//! | `osvers`, `fv` | OS version (Apple devices), firmware version      |
//! | `tsid`      | group id shared by the members of a stereo pair      |
//! | `gpn`       | group (pair) name                                    |
//! | `igl`       | `1` on the group leader                              |
//!
//! ## Stereo pairs
//!
//! Two HomePods configured as a stereo pair advertise separately but share
//! a `tsid` (only HomePods are grouped this way). Once two records with the same `tsid` have been seen they are
//! listed as **one** entry (`airplay:pair:<tsid>`, see [`StereoPair`]) and
//! the members are hidden; selecting a member selects the pair. The entry
//! stays listed while a member is offline, but can only be played with
//! every member present.

use anyhow::Result;
use log::{debug, info, warn};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo, TxtProperties};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::discovery_net::LanTargets;

/// Service type for AirPlay 1 / RAOP audio receivers.
pub const RAOP_SERVICE: &str = "_raop._tcp.local.";
/// Service type for AirPlay 2 receivers.
pub const AIRPLAY_SERVICE: &str = "_airplay._tcp.local.";

// ---------------------------------------------------------------------------
// Feature-flag bits (subset we care about). Bit numbers verified against
// OwnTone's `outputs/airplay.c` features map.
// ---------------------------------------------------------------------------

/// Bit 9 — `SupportsAirPlayAudio`. Set by every AirPlay-2 audio receiver.
pub const FEAT_AUDIO: u64 = 1 << 9;
/// Bit 40 — `SupportsBufferedAudio` (srcvers ≥ 354.54.6).
pub const FEAT_BUFFERED_AUDIO: u64 = 1 << 40;
/// Bit 41 — `SupportsPTP`. Devices with this expect IEEE-1588 PTP timing.
pub const FEAT_PTP: u64 = 1 << 41;
/// Bit 27 — `SupportsLegacyPairing`.
pub const FEAT_LEGACY_PAIRING: u64 = 1 << 27;
/// Bit 43 — `SupportsSystemPairing`.
pub const FEAT_SYSTEM_PAIRING: u64 = 1 << 43;
/// Bit 46 — `SupportsHKPairingAndAccessControl`.
pub const FEAT_HK_PAIRING: u64 = 1 << 46;
/// Bit 48 — `SupportsCoreUtilsPairingAndEncryption`. When set the device
/// accepts HomeKit *transient* pairing (PIN-less, the path we use).
pub const FEAT_TRANSIENT_PAIRING: u64 = 1 << 48;

/// Whether an Apple TV or a HomePod that offers AirPlay 2 (see
/// [`AirPlayRenderer::supports_airplay2`]) is tried over AirPlay 2 before
/// AirPlay 1, by what it announces it can do. Since tvOS 27 and HomePod
/// Software 27, Apple TVs and HomePods are reported to refuse third-party
/// AirPlay 1 (a 403 on the first request) or to accept it and play
/// nothing, which no fallback can follow; the senders with reports from
/// those devices all send AirPlay 2 when it is offered. AirPlay 1 stays the
/// fallback after an error. Going back (false): an Apple TV with a usable
/// AirPlay 1 record gets AirPlay 1 first, as before (HomePods go AirPlay 2
/// first either way: they require it).
pub const APPLE_DEVICES_AIRPLAY2_FIRST: bool = true;

/// Whether an Apple TV that also has a usable AirPlay 1 record is offered
/// the buffered stream on the general AirPlay 2 path. Such an Apple TV went
/// AirPlay 1 first until [`APPLE_DEVICES_AIRPLAY2_FIRST`], so it got the
/// realtime stream on either delay choice; and on OS 27 the buffered
/// stream's anchor is reported to be refused without `networkTimeFlags`,
/// which this app doesn't send. So its longer delay stays the realtime
/// stream at that delay. An Apple TV without a usable
/// AirPlay 1 record went AirPlay 2 first before and keeps the buffered
/// stream it was offered there. Going back (true): an Apple TV that
/// announces bit 40 is offered the buffered stream on the longer delay, as
/// any other receiver.
pub const APPLE_TV_BUFFERED_STREAM: bool = false;

/// How the models Apple's receivers announce begin (`am=` on AirPlay 1,
/// `model` on AirPlay 2): HomePods, Apple TVs, AirPort Express, Macs.
const APPLE_MODEL_PREFIXES: [&str; 5] = ["AudioAccessory", "AppleTV", "AirPort", "Mac", "iMac"];

/// Which audio transport we'll use to talk to a receiver. Saved in a
/// speaker's record of its ways of sending (`airplay::record`) as
/// `airplay1` or `airplay2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Transport {
    /// AirPlay 1 / RAOP: unencrypted (`et=0`) or RSA-AES (`et=1`), no
    /// pairing. The existing `rtsp.rs` + `rtp.rs` path handles this.
    #[serde(rename = "airplay1")]
    RaopLegacy,
    /// AirPlay 2 with HomeKit transient pairing + ChaCha20-Poly1305.
    /// Required by HomePod and AP2-only receivers.
    #[serde(rename = "airplay2")]
    AirPlay2,
}

/// One resolved AirPlay receiver, merged across both service types.
#[derive(Debug, Clone)]
pub struct AirPlayRenderer {
    /// Friendly name shown to the user.
    pub friendly_name: String,
    /// Stable ID — the MAC address, normalised to upper-case hex with no
    /// separators (`B8E93735AC11`). Survives device renames / DHCP churn.
    pub mac_id: String,
    /// IPv4 of the receiver (we prefer v4 over v6 for socket simplicity).
    pub ip: IpAddr,
    /// RTSP port advertised by `_raop._tcp` (the legacy audio endpoint).
    /// 0 if the device only advertises `_airplay._tcp`.
    pub port: u16,
    /// RTSP port advertised by `_airplay._tcp` (the AirPlay-2 endpoint),
    /// if present (usually 7000).
    pub airplay_port: Option<u16>,
    /// Encryption types from RAOP `et=` (0=none 1=RSA 3=FairPlay 4=MFi-SAP
    /// 5=FairPlay SAPv2.5); see the table at the top of this module.
    pub encryption_types: Vec<u8>,
    /// Codec ids from RAOP `cn=` (1=ALAC).
    pub codecs: Vec<u8>,
    /// True if the RAOP service set `pw=true` (password protected). These
    /// are supported: the session answers RTSP Digest auth with the
    /// stored password, and the window asks for one.
    pub password_protected: bool,
    /// The RAOP `ek=1` flag — "encryption key (expected)". Classic
    /// AirPort Express advertises it and genuinely wants an RSA-wrapped
    /// key; shairport advertises it too but also accepts plaintext. We
    /// use it (with the model) to decide whether to encrypt (see
    /// [`AirPlayRenderer::prefers_rsa_encryption`]).
    pub encryption_key_required: bool,
    /// 64-bit AirPlay-2 `features`/`ft` bitfield, if the device advertised
    /// `_airplay._tcp`.
    pub features: Option<u64>,
    /// Device HomeKit public key (`pk`, hex) from `_airplay._tcp`.
    pub pk: Option<String>,
    /// Model string (`am=` on RAOP or `model` on AirPlay), e.g.
    /// `AudioAccessory5,1` for a HomePod.
    pub model: Option<String>,
    /// Group TXT keys from `_airplay._tcp`, when the device advertises a
    /// group id.
    pub group: Option<GroupTxt>,
    /// Set on the synthetic entry that stands for a whole stereo pair.
    pub pair: Option<StereoPair>,
    /// What the `_raop._tcp` announcement says beyond the fields above.
    pub raop: RaopDetails,
    /// What it announces about its software (see [`announced_firmware`]),
    /// for the record kept of each way of sending to it: a fact noted on
    /// one firmware isn't taken for another (`record::same_firmware`).
    pub firmware: Option<String>,
}

/// Details of a receiver's `_raop._tcp` announcement. Default (empty)
/// for a receiver without one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RaopDetails {
    /// Manufacturer from the companion _airplay record, when available.
    pub airplay_manufacturer: Option<String>,
    /// The TXT record as announced, in order, for the log of a connect.
    pub txt: Vec<(String, String)>,
    /// Every IPv4 address announced for the service, in the order a
    /// connect tries them (see [`order_addresses`]); `ip` is the first.
    pub addresses: Vec<IpAddr>,
    /// `tp`: the transports it offers (`UDP`, `TCP`), when it says.
    pub transports: Option<Vec<String>>,
    /// The status flags it announces: `_airplay._tcp`'s `flags`, else
    /// `_raop._tcp`'s `sf` (see [`AirPlayRenderer::another_device_sending`]).
    pub status_flags: Option<u32>,
    /// `md`: the metadata it takes: 0 track text, 1 artwork, 2 progress.
    pub metadata: Vec<u8>,
    /// The `_raop._tcp` instance (full name, lower case) this entry
    /// describes.
    pub instance: Option<String>,
    /// Set when another live instance claimed this entry's identity (MAC)
    /// before it. Gates ask [`AirPlayRenderer::is_newcomer`]: a newcomer
    /// is played only when a person picks it (by its own id,
    /// `airplay:<MAC>/<instance>`), one session at a time, is never folded
    /// into a stereo pair or taken as another entry's AirPlay 2 sibling,
    /// and nothing stored for a speaker is used with it.
    pub newcomer: bool,
}

/// May a connect go to `ip`, an address a receiver announced? Each is
/// judged by the classification UPnP discovery uses
/// ([`LanTargets::refusal`]; an IPv4-mapped IPv6 address counts as the
/// IPv4 address it carries): this PC (loopback, one of its own addresses)
/// and what is no device's address (unspecified, multicast, broadcast,
/// a subnet's own address) are dropped; an address outside this PC's
/// subnets stays (a speaker on another VLAN, announced through an mDNS
/// repeater). Only IPv4: AirPlay 1 has never connected over IPv6 here,
/// and this PC's own IPv6 addresses aren't known to the classification.
/// A receiver running on this PC is added by address instead.
pub fn may_contact(ip: IpAddr, lan: &LanTargets) -> bool {
    let ip = crate::stream_gate::canonical_ip(ip);
    match lan.refusal(ip) {
        None | Some(crate::discovery_net::Refusal::Elsewhere(_)) => ip.is_ipv4(),
        Some(_) => false,
    }
}

/// The addresses of `addrs` a connect tries, in order: the one that last
/// carried a session in this run, then those on a subnet of one of this
/// PC's adapters, then other routable ones, then link-local, each group by
/// address so the order is the same on every start. Only addresses a
/// connect may go to are kept (see [`may_contact`]); link-local addresses
/// stay, since a PC and a speaker on a link with no DHCP use them.
pub fn order_addresses(addrs: &[IpAddr], working: Option<IpAddr>, lan: &LanTargets) -> Vec<IpAddr> {
    let class = |a: &IpAddr| -> u8 {
        let link_local = matches!(a, IpAddr::V4(v4) if v4.is_link_local());
        if Some(*a) == working {
            0
        } else if lan.allows(*a) {
            1
        } else if !link_local {
            2
        } else {
            3
        }
    };
    let mut v: Vec<IpAddr> = addrs.iter().copied().filter(|a| may_contact(*a, lan)).collect();
    v.sort_by_key(|a| (class(a), *a));
    v.dedup();
    v
}

/// Most TXT entries, and characters per value, a log line shows.
const TXT_LOG_ENTRIES: usize = 40;
const TXT_LOG_VALUE_CHARS: usize = 100;

impl RaopDetails {
    /// The TXT record for a log line: `key="value"` pairs, values quoted
    /// and escaped (they come from the network) and cut short.
    pub fn txt_line(&self) -> String {
        let mut parts: Vec<String> = self
            .txt
            .iter()
            .take(TXT_LOG_ENTRIES)
            .map(|(k, v)| {
                let mut cut: String = v.chars().take(TXT_LOG_VALUE_CHARS).collect();
                if cut.len() < v.len() {
                    cut.push('…');
                }
                format!("{}={:?}", k.escape_debug(), cut)
            })
            .collect();
        if self.txt.len() > TXT_LOG_ENTRIES {
            parts.push(format!("(and {} more)", self.txt.len() - TXT_LOG_ENTRIES));
        }
        parts.join(" ")
    }
}

/// Group-related TXT keys of one receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupTxt {
    /// `tsid`, normalised (trimmed, lower-case).
    pub tsid: String,
    /// `gpn` — the group's display name.
    pub name: Option<String>,
    /// `igl=1` — this member leads the group.
    pub leader: bool,
}

/// A stereo pair: members seen sharing one `tsid`.
#[derive(Debug, Clone)]
pub struct StereoPair {
    pub tsid: String,
    /// Members currently discovered, leader first.
    pub members: Vec<AirPlayRenderer>,
    /// Number of remembered members, including any currently offline.
    pub expected: usize,
}

impl StereoPair {
    /// Every known member is present.
    pub fn is_complete(&self) -> bool {
        self.members.len() == 2 && self.expected == 2
    }
}

/// The status flag `ReceiverSessionIsActive` (bit 17): set while the
/// receiver receives anything over AirPlay. Bit and name from the
/// openairplay project's public description of the AirPlay protocol
/// (its "Status Flags" table); not seen on a receiver here.
pub const RECEIVER_SESSION_IS_ACTIVE: u32 = 1 << 17;

impl AirPlayRenderer {
    /// Whether its announcement says a device sends to it now. While this
    /// PC sends to it, that device is this PC.
    pub fn another_device_sending(&self) -> bool {
        self.raop.status_flags.is_some_and(|f| f & RECEIVER_SESSION_IS_ACTIVE != 0)
    }

    /// Stable identifier used by the UI / persistence layer. Prefixed so
    /// it can't collide with the UPnP `Renderer::stable_id()`.
    pub fn stable_id(&self) -> String {
        match (&self.pair, self.raop.newcomer.then_some(self.raop.instance.as_deref()).flatten()) {
            (Some(p), _) => format!("{}{}", PAIR_ID_PREFIX, p.tsid),
            (None, Some(instance)) => format!("airplay:{}/{}", self.mac_id, instance),
            (None, None) => format!("airplay:{}", self.mac_id),
        }
    }

    /// The id of this entry's own announcement, `airplay:<MAC>/<instance>`
    /// (a newcomer's id; see [`is_instance_id`]), whether it is marked a
    /// newcomer now or not. `None` for a pair or a record without one.
    pub fn instance_id(&self) -> Option<String> {
        if self.pair.is_some() {
            return None;
        }
        self.raop.instance.as_ref().map(|i| format!("airplay:{}/{}", self.mac_id, i))
    }

    /// True if this device exposes a usable **legacy RAOP** path: a RAOP
    /// port, ALAC, and either no encryption or Apple-RSA (i.e. not a
    /// FairPlay-only `et`). Password-protected (`pw=true`) receivers are
    /// supported — we speak RTSP Digest auth.
    ///
    /// A receiver that also has an AirPlay 2 path is judged by the rule it
    /// has always been routed by: its record must list ALAC (`cn` 1) and
    /// plaintext or RSA (`et` 0 or 1), else it plays over AirPlay 2 only.
    /// For one without, the record is read as the reference senders read
    /// it: no codec list means ALAC (every RAOP receiver plays it; OwnTone
    /// never reads `cn`), no `et`, or `et` with 4 but neither 0 nor 1,
    /// means plaintext (see [`Self::raop_encryption_types`]), and a `tp`
    /// that names transports without UDP rules it out (OwnTone discards
    /// those; we have no TCP transport).
    pub fn supports_legacy_raop(&self) -> bool {
        if self.port == 0 {
            return false;
        }
        if self.supports_airplay2() {
            let et = &self.encryption_types;
            return self.codecs.contains(&1) && (et.contains(&0) || et.contains(&1));
        }
        if let Some(tp) = &self.raop.transports {
            if !tp.iter().any(|t| t.eq_ignore_ascii_case("UDP")) {
                return false;
            }
        }
        if !self.codecs.is_empty() && !self.codecs.contains(&1) {
            return false;
        }
        let et = self.raop_encryption_types();
        et.contains(&0) || et.contains(&1)
    }

    /// Does this entry stand for a newcomer (see [`RaopDetails::newcomer`]):
    /// it is one, or a pair with one among its members?
    pub fn is_newcomer(&self) -> bool {
        self.raop.newcomer || self.pair.as_ref().is_some_and(|p| p.members.iter().any(|m| m.raop.newcomer))
    }

    /// Does the receiver take track text (`md` lists 0)? OwnTone sends
    /// text only then (`RAOP_MD_WANTS_TEXT`), libraop likewise.
    pub fn wants_track_text(&self) -> bool {
        self.raop.metadata.contains(&0)
    }

    /// The `et` list to go by: as announced, with plaintext (0) added when
    /// the receiver announced none, or announced MFi (4) without 0 or 1.
    /// The reference senders stream plaintext to both: OwnTone reads `et`
    /// only to decide on `/auth-setup` and encrypts only for `ek=1` or a
    /// classic AirPort Express; libraop sends `/auth-setup` when `et`
    /// lists 4 and encrypts only when its caller asks.
    pub fn raop_encryption_types(&self) -> Vec<u8> {
        let et = &self.encryption_types;
        if et.is_empty() {
            return vec![0];
        }
        let mut et = et.clone();
        if et.contains(&4) && !et.contains(&0) && !et.contains(&1) {
            et.insert(0, 0);
        }
        et
    }

    /// Whether to encrypt the audio with the RSA-wrapped-key path rather
    /// than stream plaintext. Reference behaviour (OwnTone/libraop):
    /// classic AirPort Express genuinely *requires* AES, while sending
    /// RSA keys to a device that only does plaintext breaks it — so we
    /// only turn it on for the receiver classes that want it:
    ///
    ///   * the device advertised `ek=1` (AirPort Express gen1, shairport —
    ///     the latter also accepts plaintext, so RSA is safe there), or
    ///   * the model is a gen2 802.11n AirPort Express (`am=AirPort4,x`;
    ///     OwnTone's `APEX2` class, which it force-encrypts).
    ///
    /// **A device advertising `et=4` (the AirPlay-2 era, incl. Sonos and
    /// the AP2 `AirPort10,x`) always takes plaintext** — matching OwnTone,
    /// which force-disables encryption for those. So `et=1` must be on
    /// offer AND `et=4` must be absent. Everything else — Apple TV,
    /// third-party `et=0,4`, and non-AirPort models — stays plaintext.
    pub fn prefers_rsa_encryption(&self) -> bool {
        if !self.encryption_types.contains(&1) || self.encryption_types.contains(&4) {
            return false;
        }
        if self.encryption_key_required {
            return true;
        }
        // OwnTone's APEX2 (gen2 802.11n) is exactly `am=AirPort4,x`; other
        // `AirPort*` models (APEX3, e.g. AirPort10,x) it streams plaintext.
        self.model
            .as_deref()
            .map(|m| m.starts_with("AirPort4"))
            .unwrap_or(false)
    }

    /// True if this device is reachable via the AirPlay-2 HomeKit path:
    /// it advertises `_airplay._tcp` audio support plus a HomeKit
    /// pairing/encryption capability we can satisfy (transient pairing).
    pub fn supports_airplay2(&self) -> bool {
        let Some(ft) = self.features else {
            return false;
        };
        if self.airplay_port.is_none() {
            return false;
        }
        if ft & FEAT_AUDIO == 0 {
            return false;
        }
        // We implement *transient* pairing, advertised by bit 48; bit 46
        // (HK pairing + access control) is the broader capability HomePods
        // and Apple TVs set. Either is sufficient for us to attempt it.
        ft & (FEAT_TRANSIENT_PAIRING | FEAT_HK_PAIRING) != 0
    }

    /// True if this device *requires* the AirPlay-2 path — i.e. it won't
    /// play via legacy RAOP. HomePods (model `AudioAccessory*`) gate all
    /// audio on HomeKit pairing even though they still advertise a RAOP
    /// service, so we route them to AP2 regardless of their `et` list.
    pub fn requires_airplay2(&self) -> bool {
        if self.is_homepod() || self.pair.is_some() {
            return true;
        }
        // No usable legacy path but a usable AP2 path ⇒ AP2 is required.
        self.supports_airplay2() && !self.supports_legacy_raop()
    }

    /// HomePod / HomePod mini detection by model prefix.
    pub fn is_homepod(&self) -> bool {
        self.model
            .as_deref()
            .map(|m| m.starts_with("AudioAccessory"))
            .unwrap_or(false)
    }

    /// Apple TV detection by model prefix (`AppleTV6,2`).
    pub fn is_apple_tv(&self) -> bool {
        self.model.as_deref().is_some_and(|m| m.starts_with("AppleTV"))
    }

    /// A HomePod mini, by model: `AudioAccessory5,x`, and the second
    /// generation's `AudioAccessory11,x`.
    pub fn is_homepod_mini(&self) -> bool {
        self.model.as_deref().is_some_and(|m| m.starts_with("AudioAccessory5,") || m.starts_with("AudioAccessory11,"))
    }

    /// Folding needs one unambiguous native speaker at the same address.
    pub(crate) fn can_fold_with_upnp(&self, unique: bool) -> bool {
        unique && self.pair.is_none() && !self.is_newcomer() && self.transport().is_some()
    }

    /// Whether the model identifies an Apple receiver.
    pub fn is_apple(&self) -> bool {
        self.model.as_deref().is_some_and(|m| APPLE_MODEL_PREFIXES.iter().any(|p| m.starts_with(p)))
    }

    /// Whether what it announces says it takes AirPlay 2: its
    /// `_airplay._tcp` record does ([`Self::supports_airplay2`]), or the
    /// features word its `_raop._tcp` record carries (`ft`) has the audio
    /// bit and a HomeKit pairing bit, as AirPlay 2 receivers' records do
    /// before their `_airplay._tcp` record has been seen.
    pub fn announces_airplay2(&self) -> bool {
        let raop_features = self
            .raop
            .txt
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("ft") || k.eq_ignore_ascii_case("features"))
            .and_then(|(_, v)| parse_features(v));
        self.supports_airplay2()
            || raop_features.is_some_and(|ft| ft & FEAT_AUDIO != 0 && ft & (FEAT_TRANSIENT_PAIRING | FEAT_HK_PAIRING) != 0)
    }

    /// Whether a connect tries AirPlay 2 before AirPlay 1: the receiver
    /// requires it ([`Self::requires_airplay2`]), or it is an Apple TV or a
    /// HomePod that offers it ([`APPLE_DEVICES_AIRPLAY2_FIRST`]). AirPlay 1
    /// stays the fallback after an error. A speaker's record can put
    /// AirPlay 2 first too (see `App::airplay_route`).
    pub fn airplay2_first(&self) -> bool {
        self.requires_airplay2()
            || (APPLE_DEVICES_AIRPLAY2_FIRST && (self.is_apple_tv() || self.is_homepod()) && self.supports_airplay2())
    }

    /// Whether the general AirPlay 2 path offers this receiver the buffered
    /// stream when that is what its delay asks for: it announces it (bit 40),
    /// and it isn't an Apple TV that also has a usable AirPlay 1 record
    /// ([`APPLE_TV_BUFFERED_STREAM`]).
    pub fn offers_buffered_stream(&self) -> bool {
        self.supports_buffered_audio()
            && (APPLE_TV_BUFFERED_STREAM || !(self.is_apple_tv() && self.supports_legacy_raop()))
    }

    /// True if the device expects IEEE-1588 PTP timing (feature bit 41).
    /// HomePods set this; many older AP2 devices accept NTP instead.
    pub fn expects_ptp(&self) -> bool {
        self.features.map(|f| f & FEAT_PTP != 0).unwrap_or(false)
    }

    /// True if the device supports buffered audio (feature bit 40) — the
    /// TCP type-103 stream modern iOS senders use. Current Sonos firmware
    /// appears to *only* actually play this stream kind.
    pub fn supports_buffered_audio(&self) -> bool {
        self.features.map(|f| f & FEAT_BUFFERED_AUDIO != 0).unwrap_or(false)
    }

    /// The transport this device is listed under, if any: whether it can
    /// be played at all, and over what for a pair and for a newcomer (each
    /// is played over this one only). Legacy RAOP for devices that support
    /// it and don't *require* AP2 (Sonos, AirPort Express, an Apple TV with
    /// a usable AirPlay 1 record), AP2 for HomePods and AP2-only receivers.
    /// A connect to any other device tries both, in the order
    /// [`Self::airplay2_first`] and the speaker's record give.
    pub fn transport(&self) -> Option<Transport> {
        // A pair is played over AirPlay 2 by every member, so all of them
        // must be present and reachable that way.
        if let Some(p) = &self.pair {
            let ok = p.is_complete() && p.members.iter().all(|m| m.supports_airplay2());
            return ok.then_some(Transport::AirPlay2);
        }
        if self.requires_airplay2() {
            return self.supports_airplay2().then_some(Transport::AirPlay2);
        }
        if self.supports_legacy_raop() {
            return Some(Transport::RaopLegacy);
        }
        if self.supports_airplay2() {
            return Some(Transport::AirPlay2);
        }
        None
    }

    /// True if we have *any* path to this device.
    pub fn is_supported(&self) -> bool {
        self.transport().is_some()
    }
}

// ---------------------------------------------------------------------------
// Per-service partial records. RAOP records are kept per announced
// instance (the MAC in an instance name is only a claim), AirPlay ones by
// MAC; they are merged on read so resolution order (and one service
// vanishing) can't corrupt the other half.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct RaopInfo {
    /// The instance's full name, lower case: what identifies it.
    fullname: String,
    metadata: Vec<u8>,
    /// The MAC the instance name claims.
    mac: String,
    transports: Option<Vec<String>>,
    friendly_name: String,
    txt: Vec<(String, String)>,
    /// Its IPv4 addresses, sorted.
    addresses: Vec<IpAddr>,
    /// When this instance was first resolved, in resolution order (kept
    /// when it is resolved again).
    first_seen: u64,
    port: u16,
    encryption_types: Vec<u8>,
    codecs: Vec<u8>,
    password_protected: bool,
    encryption_key_required: bool,
    model: Option<String>,
    /// `sf`.
    status_flags: Option<u32>,
}

#[derive(Debug, Clone, Default)]
struct AirPlayInfo {
    manufacturer: Option<String>,
    /// `flags`.
    status_flags: Option<u32>,
    friendly_name: String,
    /// Its IPv4 addresses, sorted.
    addresses: Vec<IpAddr>,
    port: u16,
    features: Option<u64>,
    pk: Option<String>,
    model: Option<String>,
    group: Option<GroupTxt>,
    /// `osvers`, `srcvers`, `fv`.
    software: Software,
}

/// Stable-id prefix of a stereo-pair entry.
pub const PAIR_ID_PREFIX: &str = "airplay:pair:";

/// How long this PC's adapter list is reused for ordering addresses.
const LAN_REFRESH: Duration = Duration::from_secs(5);

/// This PC's networks, for ordering addresses: read again every
/// [`LAN_REFRESH`], or fixed (tests).
#[derive(Default)]
struct LanView {
    fixed: Option<LanTargets>,
    cached: Mutex<Option<(Instant, LanTargets)>>,
}

impl LanView {
    fn get(&self) -> LanTargets {
        if let Some(f) = &self.fixed {
            return f.clone();
        }
        let mut c = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        match c.as_ref() {
            Some((at, lan)) if at.elapsed() < LAN_REFRESH => lan.clone(),
            _ => {
                let lan = LanTargets::current();
                *c = Some((Instant::now(), lan.clone()));
                lan
            }
        }
    }
}

/// Most `_raop._tcp` instances kept, and most claiming one identity
/// (MAC): far beyond any real network (a rename shows two for a while,
/// two receiver programs on one machine may share one), small enough that
/// building the list on every repaint stays cheap whatever is announced.
/// Instances past either bound are not listed (and logged once); the ones
/// seen first stay, so an incumbent is never pushed out.
const MAX_RAOP_INSTANCES: usize = 256;
const MAX_CLAIMS_PER_IDENTITY: usize = 4;
/// Most `_airplay._tcp` records kept (one per device ID), on the same
/// reasoning.
const MAX_AIRPLAY_RECORDS: usize = 256;

/// Does `id` have the form `airplay:<MAC>/<instance>`? Only a newcomer's
/// id has it (see [`AirPlayRenderer::stable_id`]): it names that one
/// announcement, so nothing is stored under it, even once the conflict
/// has ended and the record is no longer marked.
pub fn is_instance_id(id: &str) -> bool {
    id.strip_prefix("airplay:")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(mac, instance)| !mac.is_empty() && !mac.contains(':') && !instance.is_empty())
}

/// A remembered pair none of whose HomePods was on the network for this
/// long is forgotten.
const PAIR_RETENTION_SECS: u64 = 90 * DAY_SECS;
const DAY_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(from = "StoredPair")]
pub struct RememberedPair {
    pub members: BTreeSet<String>,
    pub last_seen: u64,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum StoredPair {
    Dated { members: BTreeSet<String>, last_seen: u64 },
    Members(BTreeSet<String>),
}

impl From<StoredPair> for RememberedPair {
    fn from(value: StoredPair) -> Self {
        match value {
            StoredPair::Dated { members, last_seen } => Self { members, last_seen },
            StoredPair::Members(members) => Self { members, last_seen: crate::watcher::unix_now() },
        }
    }
}

impl RememberedPair {
    pub(crate) fn recent(&self, now: u64) -> bool {
        now.saturating_sub(self.last_seen) < PAIR_RETENTION_SECS
    }

    /// One of the pair's HomePods is on the network now. The date moves
    /// once a day: it is saved with the settings, which are then not
    /// written at every announcement of a HomePod.
    fn seen(&mut self, now: u64) {
        if self.last_seen / DAY_SECS != now / DAY_SECS {
            self.last_seen = now;
        }
    }
}

/// Shared discovery state. Mirrors `ssdp::DiscoveryState` semantics.
#[derive(Default)]
pub struct AirPlayDiscoveryState {
    /// `_raop._tcp` records by instance fullname (lower case).
    raop: Mutex<HashMap<String, RaopInfo>>,
    /// Resolutions so far, for [`RaopInfo::first_seen`].
    resolved: AtomicU64,
    /// MAC → the address that last carried a session in this run.
    working: Mutex<HashMap<String, IpAddr>>,
    /// Announcements not listed because of their addresses, reported once.
    reported: crate::discovery_net::Reported,
    lan: LanView,
    airplay: Mutex<HashMap<String, AirPlayInfo>>,
    /// `_airplay._tcp` instance fullname → MAC, so a removal (which only
    /// names the instance) can evict the right record.
    airplay_names: Mutex<HashMap<String, String>>,
    /// The two admitted identities survive a goodbye and a restart.
    pair_members: Mutex<BTreeMap<String, RememberedPair>>,
}

impl AirPlayDiscoveryState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Snapshot of currently-known receivers, sorted by friendly name.
    /// Stereo-pair members are folded into one entry per pair.
    pub fn renderers(&self) -> Vec<AirPlayRenderer> {
        let (singles, memory) = {
            let lan = self.lan.get();
            let working = self.working.lock().unwrap().clone();
            let raop = self.raop.lock().unwrap();
            let airplay = self.airplay.lock().unwrap();
            // One pass to group instances by identity.
            let mut by_mac: HashMap<&str, Vec<&RaopInfo>> = HashMap::new();
            for r in raop.values() {
                by_mac.entry(r.mac.as_str()).or_default().push(r);
            }
            let mut macs: BTreeSet<String> = BTreeSet::new();
            macs.extend(by_mac.keys().map(|m| m.to_string()));
            macs.extend(airplay.keys().cloned());
            let singles = macs.into_iter()
                .flat_map(|mac| {
                    let claims = by_mac.get(mac.as_str()).cloned().unwrap_or_default();
                    entries_for(&mac, &claims, airplay.get(&mac), working.get(&mac).copied(), &lan)
                })
                .collect::<Vec<_>>();
            (singles, self.pair_members.lock().unwrap().clone())
        };
        let mut v = fold_pairs(singles, &memory);
        v.sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name));
        v
    }

    /// Find by our public `stable_id()` (i.e. with the `airplay:` prefix).
    /// A stereo-pair member's id resolves to its pair: playing one member
    /// alone would break the pair. While several instances claim one MAC,
    /// the plain id finds the incumbent (see `entries_for`), and
    /// `airplay:<MAC>/<instance>` the instance it names, also once the
    /// conflict is over.
    pub fn find_by_id(&self, id: &str) -> Option<AirPlayRenderer> {
        let rest = id.strip_prefix("airplay:")?;
        let lan = self.lan.get();
        let working = self.working.lock().unwrap();
        let raop = self.raop.lock().unwrap();
        let airplay = self.airplay.lock().unwrap();
        let entries = |mac: &str| {
            let claims = raop.values().filter(|r| r.mac == mac).collect::<Vec<_>>();
            entries_for(mac, &claims, airplay.get(mac), working.get(mac).copied(), &lan)
        };
        let memory = self.pair_members.lock().unwrap();
        let pair = if let Some(tsid) = id.strip_prefix(PAIR_ID_PREFIX) {
            Some(memory.get_key_value(tsid).filter(|(_, p)| p.members.len() == 2)?)
        } else if let Some((mac, instance)) = rest.split_once('/') {
            let instance = instance.to_ascii_lowercase();
            return entries(mac).into_iter().find(|r| r.raop.instance.as_deref() == Some(instance.as_str()));
        } else {
            memory.iter().find(|(_, p)| p.members.len() == 2 && p.members.contains(rest))
        };
        let incumbent = |mac: &str| entries(mac).into_iter().find(|r| !r.is_newcomer());
        match pair {
            Some((tsid, p)) => pair_renderer(tsid.clone(), p.members.iter().filter_map(|mac| incumbent(mac)).collect()),
            None => incumbent(rest),
        }
    }

    /// A session to `r` came up (RECORD answered, any password
    /// accepted): its address is tried first from now on. A session on a
    /// newcomer changes nothing: it is one session, nothing more.
    pub fn note_session(&self, r: &AirPlayRenderer) {
        if !r.raop.newcomer {
            self.working.lock().unwrap().insert(r.mac_id.clone(), r.ip);
        }
    }

    #[cfg(test)]
    pub(crate) fn working_address(&self, mac: &str) -> Option<IpAddr> {
        self.working.lock().unwrap().get(mac).copied()
    }

    /// A resolution, as the browse threads deliver it (for tests
    /// elsewhere in the crate).
    #[cfg(test)]
    pub(crate) fn ingest_for_tests(&self, service: &str, info: &ServiceInfo) {
        ingest_resolution(self, service, info);
    }

    /// A goodbye, as the browse threads deliver it (for tests elsewhere in
    /// the crate).
    #[cfg(test)]
    pub(crate) fn remove_for_tests(&self, service: &str, fullname: &str) {
        ingest_removal(self, service, fullname);
    }

    #[cfg(test)]
    pub(crate) fn with_lan(lan: LanTargets) -> Self {
        Self { lan: LanView { fixed: Some(lan), cached: Mutex::new(None) }, ..Default::default() }
    }

    /// The stereo pairs seen: each pair's group id and the identities of
    /// its HomePods (only pairs of two).
    pub fn pair_memory(&self) -> BTreeMap<String, RememberedPair> {
        let raop = self.raop.lock().unwrap();
        let airplay = self.airplay.lock().unwrap();
        let now = crate::watcher::unix_now();
        let mut memory = self.pair_members.lock().unwrap();
        let before = memory.len();
        memory.retain(|_, pair| {
            // A live record can be renewed without a new resolution event.
            if pair.last_seen / DAY_SECS != now / DAY_SECS && pair.members.iter().any(|id|
                airplay.contains_key(id) || raop.values().any(|r| r.mac == *id)) {
                pair.seen(now);
            }
            pair.recent(now)
        });
        if memory.len() != before {
            drop(memory);
            self.reconcile_pairs(&raop, &airplay, None);
            memory = self.pair_members.lock().unwrap();
        }
        memory.iter().filter(|(_, p)| p.members.len() == 2).map(|(id, p)| (id.clone(), p.clone())).collect()
    }

    pub fn remember_pairs(&self, pairs: &BTreeMap<String, RememberedPair>) {
        let now = crate::watcher::unix_now();
        let mut memory = self.pair_members.lock().unwrap();
        memory.extend(pairs.iter().filter(|(_, p)| p.members.len() == 2 && p.recent(now))
            .map(|(id, p)| (id.clone(), p.clone())));
    }

    /// Launch reconnect for a saved stereo pair (or a saved id of one of
    /// its members): wait up to `max` for every member to resolve and
    /// return the pair's id. `None` when the id isn't a HomePod pair (or
    /// a possible member of one) or the pair didn't complete in time.
    pub fn wait_for_pair(&self, id: &str, max: Duration) -> Option<String> {
        let deadline = std::time::Instant::now() + max;
        loop {
            match pair_launch_step(id, self.find_by_id(id).as_ref()) {
                PairLaunch::Ready(pair_id) => return Some(pair_id),
                PairLaunch::NotAPair => return None,
                PairLaunch::Wait if std::time::Instant::now() >= deadline => return None,
                PairLaunch::Wait => thread::sleep(Duration::from_millis(250)),
            }
        }
    }

    /// Store the record of one `_raop._tcp` instance, replacing what that
    /// instance announced before (a new address included).
    fn upsert_raop(&self, mut info: RaopInfo) {
        let mut raop = self.raop.lock().unwrap();
        let known = raop.get(&info.fullname).map(|r| r.first_seen);
        if known.is_none() {
            // A new instance. Bounded, so a flood of made-up announcements
            // can't make the list (built on every repaint) expensive; what
            // is kept is the instances seen first, the incumbents among
            // them.
            let same_identity = raop.values().filter(|r| r.mac == info.mac).count();
            if same_identity >= MAX_CLAIMS_PER_IDENTITY || raop.len() >= MAX_RAOP_INSTANCES {
                let name = crate::discovery_net::shown(&info.fullname);
                self.reported.once(&format!("airplay-full:{}", info.fullname), || {
                    format!("AirPlay: not listing {}: too many AirPlay receivers, or claims of one identity, announced", name)
                });
                return;
            }
            if let Some(other) = raop.values().find(|r| r.mac == info.mac) {
                let (name, theirs) = (crate::discovery_net::shown(&info.fullname), crate::discovery_net::shown(&other.fullname));
                let (ours_at, theirs_at) = (info.addresses.clone(), other.addresses.clone());
                self.reported.once(&format!("airplay-claim:{}", info.fullname), || {
                    format!(
                        "AirPlay: {} at {:?} announces the identity of {} at {:?}; it is listed as another receiver with the same ID",
                        name, ours_at, theirs, theirs_at
                    )
                });
            }
        }
        info.first_seen = known.unwrap_or_else(|| self.resolved.fetch_add(1, Ordering::Relaxed));
        let mac = info.mac.clone();
        raop.insert(info.fullname.clone(), info);
        self.reconcile_pairs(&raop, &self.airplay.lock().unwrap(), Some(&mac));
    }

    fn upsert_airplay(&self, mac: String, fullname: &str, info: AirPlayInfo) {
        let raop = self.raop.lock().unwrap();
        let mut names = self.airplay_names.lock().unwrap();
        let mut airplay = self.airplay.lock().unwrap();
        if !airplay.contains_key(&mac) && airplay.len() >= MAX_AIRPLAY_RECORDS {
            let name = crate::discovery_net::shown(fullname);
            self.reported.once(&format!("airplay2-full:{}", fullname), || {
                format!("AirPlay: not listing {}: too many AirPlay 2 receivers announced", name)
            });
            return;
        }
        names.retain(|n, m| *m != mac || n == fullname);
        names.insert(fullname.to_string(), mac.clone());
        airplay.insert(mac.clone(), info);
        self.reconcile_pairs(&raop, &airplay, Some(&mac));
    }

    /// Reconsider current claims when either service appears or goes away.
    /// A RAOP announcement also proves its incumbent is still on the network.
    fn reconcile_pairs(&self, raop: &HashMap<String, RaopInfo>, airplay: &HashMap<String, AirPlayInfo>, seen: Option<&str>) {
        let now = crate::watcher::unix_now();
        let mut memory = self.pair_members.lock().unwrap();
        let present: BTreeSet<&str> = raop.values().map(|r| r.mac.as_str()).chain(airplay.keys().map(String::as_str)).collect();
        let claims: BTreeMap<&str, &str> = airplay.iter().filter_map(|(mac, info)| {
            if !info.model.as_deref()?.starts_with("AudioAccessory") { return None; }
            Some((mac.as_str(), info.group.as_ref()?.tsid.as_str()))
        }).collect();
        memory.retain(|tsid, pair| {
            if seen.is_some_and(|mac| pair.members.contains(mac)) { pair.seen(now); }
            pair.members.retain(|mac| !airplay.contains_key(mac) || claims.get(mac.as_str()) == Some(&tsid.as_str()));
            !pair.members.is_empty() && (pair.members.len() == 2 || pair.members.iter().any(|m| present.contains(m.as_str())))
        });
        for (mac, tsid) in claims {
            let pair = memory.entry(tsid.to_owned()).or_default();
            if pair.members.contains(mac) { continue; }
            if pair.members.len() == 2 {
                let mut missing = pair.members.iter().filter(|m| !present.contains(m.as_str()));
                match (missing.next(), missing.next()) {
                    (Some(old), None) => { let old = old.clone(); pair.members.remove(&old); }
                    _ => {
                        if seen == Some(mac) {
                            self.reported.once(&format!("pair-full:{tsid}:{mac}"), || {
                                format!("AirPlay: {} stays outside stereo pair {}", crate::discovery_net::shown(mac), crate::discovery_net::shown(tsid))
                            });
                        }
                        continue;
                    }
                }
            }
            pair.members.insert(mac.to_owned());
            pair.seen(now);
        }
    }

    /// Forget live announcements when changing interfaces.
    pub fn clear(&self) {
        let mut raop = self.raop.lock().unwrap();
        let mut names = self.airplay_names.lock().unwrap();
        let mut airplay = self.airplay.lock().unwrap();
        let now = crate::watcher::unix_now();
        self.pair_members.lock().unwrap().retain(|_, p| {
            if p.members.iter().any(|m| airplay.contains_key(m) || raop.values().any(|r| r.mac == *m)) {
                p.seen(now);
            }
            p.members.len() == 2
        });
        raop.clear();
        names.clear();
        airplay.clear();
        self.reported.clear();
    }

    /// A goodbye for one `_raop._tcp` instance removes that instance only:
    /// a renamed receiver's late goodbye for its old name leaves the new
    /// record, and a device announcing someone else's MAC can't remove
    /// theirs.
    fn remove_raop_instance(&self, fullname: &str) {
        let mut raop = self.raop.lock().unwrap();
        if let Some(old) = raop.remove(&fullname.to_ascii_lowercase()) {
            self.reconcile_pairs(&raop, &self.airplay.lock().unwrap(), Some(&old.mac));
        }
    }

    /// Evict the `_airplay._tcp` record named `fullname` — HomePods only,
    /// where it tells which stereo-pair member is offline. Other receivers
    /// keep their record (and so their routing) until re-resolved.
    fn remove_airplay_instance(&self, fullname: &str) {
        let raop = self.raop.lock().unwrap();
        let mut names = self.airplay_names.lock().unwrap();
        let Some(mac) = names.get(fullname).cloned() else { return };
        let mut airplay = self.airplay.lock().unwrap();
        let homepod = airplay
            .get(&mac)
            .and_then(|a| a.model.as_deref())
            .is_some_and(|m| m.starts_with("AudioAccessory"));
        if homepod {
            names.remove(fullname);
            airplay.remove(&mac);
            self.reconcile_pairs(&raop, &airplay, Some(&mac));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PairLaunch {
    Ready(String),
    Wait,
    NotAPair,
}

/// One step of [`AirPlayDiscoveryState::wait_for_pair`]: a complete pair
/// is ready; an incomplete pair, a pair id not resolved yet, or a HomePod
/// advertising a group id (its partner may not have resolved) is worth
/// waiting for; anything else isn't a pair.
fn pair_launch_step(id: &str, found: Option<&AirPlayRenderer>) -> PairLaunch {
    match found {
        Some(r) => match &r.pair {
            Some(p) if p.is_complete() => PairLaunch::Ready(r.stable_id()),
            Some(_) => PairLaunch::Wait,
            None if r.is_homepod() && r.group.is_some() => PairLaunch::Wait,
            None => PairLaunch::NotAPair,
        },
        None if id.starts_with(PAIR_ID_PREFIX) => PairLaunch::Wait,
        None => PairLaunch::NotAPair,
    }
}

/// Replace the members of every known pair (`memory`: tsid → MACs seen)
/// with one pair entry. The entry copies its leader's record (`igl=1`,
/// else the lowest MAC present) and is named by `gpn`, else the leader's
/// name. Pairs with no member present are omitted.
fn fold_pairs(singles: Vec<AirPlayRenderer>, memory: &BTreeMap<String, RememberedPair>) -> Vec<AirPlayRenderer> {
    // A newcomer claiming a member's MAC is never folded in: it stays an
    // entry of its own.
    let pair_of = |r: &AirPlayRenderer| -> Option<String> {
        if r.is_newcomer() {
            return None;
        }
        memory.iter().find(|(_, p)| p.members.len() == 2 && p.members.contains(&r.mac_id)).map(|(tsid, _)| tsid.clone())
    };
    let mut out = Vec::new();
    let mut grouped: HashMap<String, Vec<AirPlayRenderer>> = HashMap::new();
    for r in singles {
        match pair_of(&r) {
            Some(tsid) => grouped.entry(tsid).or_default().push(r),
            None => out.push(r),
        }
    }
    out.extend(grouped.into_iter().filter_map(|(tsid, members)| pair_renderer(tsid, members)));
    out
}

fn pair_renderer(tsid: String, mut members: Vec<AirPlayRenderer>) -> Option<AirPlayRenderer> {
    members.sort_by(|a, b| {
        let lead = |r: &AirPlayRenderer| !r.group.as_ref().is_some_and(|g| g.leader);
        lead(a).cmp(&lead(b)).then_with(|| a.mac_id.cmp(&b.mac_id))
    });
    let mut entry = members.first()?.clone();
    if let Some(name) = members.iter().find_map(|m| m.group.as_ref()?.name.as_ref()).filter(|n| !n.is_empty()) {
        entry.friendly_name = name.clone();
    }
    entry.pair = Some(StereoPair { tsid, members, expected: 2 });
    Some(entry)
}

/// The entries for one MAC. One `_raop._tcp` instance (or none) makes one
/// entry, as always. Several live instances claiming one MAC are never
/// merged, whatever their addresses: anyone can announce a receiver's
/// MAC, and with it addresses that include the receiver's own. Each is
/// listed on its own, with only what it announced, named with its
/// address. The incumbent is the instance the app knew before the
/// conflict began, the one resolved first, and nothing during the
/// conflict changes that (not a session on another one, not a newer
/// announcement): it keeps the plain id, what is stored under it, and
/// the `_airplay._tcp` record; the others are newcomers (see
/// [`RaopDetails::newcomer`]). The conflict ends when one of them goes
/// (goodbye or expiry); the one left is then an ordinary entry. A rename
/// looks like this for as long as both names are announced.
fn entries_for(mac: &str, claims: &[&RaopInfo], airplay: Option<&AirPlayInfo>, working: Option<IpAddr>, lan: &LanTargets) -> Vec<AirPlayRenderer> {
    let mut claims: Vec<&RaopInfo> = claims.to_vec();
    claims.sort_by_key(|r| r.first_seen);
    if claims.len() <= 1 {
        return merge(mac, claims.first().copied(), airplay, working, lan).into_iter().collect();
    }
    let mut out = Vec::new();
    let incumbent = merge(mac, claims.first().copied(), airplay, working, lan);
    // The speaker's own name, for the newcomers' rows.
    let speaker = incumbent
        .as_ref()
        .map(|e| e.friendly_name.clone())
        .or_else(|| claims.first().map(|r| r.friendly_name.clone()))
        .unwrap_or_else(|| mac.to_string());
    let speaker_addresses: Vec<IpAddr> = claims.first().map(|r| r.addresses.clone()).unwrap_or_default();
    if let Some(mut e) = incumbent {
        e.friendly_name = format!("{} ({})", e.friendly_name, e.ip);
        out.push(e);
    }
    for r in claims.into_iter().skip(1) {
        let Some(mut e) = merge(mac, Some(r), None, None, lan) else { continue };
        // Its own addresses before any it shares with the speaker: that is
        // where this other receiver is, and what its row shows.
        e.raop.addresses.sort_by_key(|a| speaker_addresses.contains(a));
        if let Some(first) = e.raop.addresses.first() {
            e.ip = *first;
        }
        // Says what it is, true also for two receiver programs on one
        // machine that share an identity; starting with the speaker's name
        // keeps it below the speaker's row in the sorted list.
        e.friendly_name = format!("{} — another receiver with the same ID: {} ({})", speaker, e.friendly_name, e.ip);
        e.raop.newcomer = true;
        out.push(e);
    }
    out
}

/// Build a public [`AirPlayRenderer`] from whichever partial records we
/// have for one MAC. Returns None if neither half has a usable IPv4.
fn merge(
    mac: &str,
    raop: Option<&RaopInfo>,
    airplay: Option<&AirPlayInfo>,
    working: Option<IpAddr>,
    lan: &LanTargets,
) -> Option<AirPlayRenderer> {
    let raop_addresses = raop.map(|r| order_addresses(&r.addresses, working, lan)).unwrap_or_default();
    let ip = raop_addresses
        .first()
        .copied()
        .or_else(|| airplay.and_then(|a| order_addresses(&a.addresses, working, lan).first().copied()))?;

    // Prefer the AirPlay-2 instance name (the user-set friendly name);
    // fall back to the RAOP `@`-suffix name.
    let friendly_name = airplay
        .map(|a| a.friendly_name.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| raop.map(|r| r.friendly_name.clone()).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| mac.to_string());

    Some(AirPlayRenderer {
        friendly_name,
        mac_id: mac.to_string(),
        ip,
        port: raop.map(|r| r.port).unwrap_or(0),
        airplay_port: airplay.map(|a| a.port),
        encryption_types: raop.map(|r| r.encryption_types.clone()).unwrap_or_default(),
        codecs: raop.map(|r| r.codecs.clone()).unwrap_or_default(),
        password_protected: raop.map(|r| r.password_protected).unwrap_or(false),
        encryption_key_required: raop.map(|r| r.encryption_key_required).unwrap_or(false),
        features: airplay.and_then(|a| a.features),
        pk: airplay.and_then(|a| a.pk.clone()),
        model: airplay
            .and_then(|a| a.model.clone())
            .or_else(|| raop.and_then(|r| r.model.clone())),
        group: airplay.and_then(|a| a.group.clone()),
        pair: None,
        raop: RaopDetails {
            airplay_manufacturer: airplay.and_then(|a| a.manufacturer.clone()),
            txt: raop.map(|r| r.txt.clone()).unwrap_or_default(),
            addresses: raop_addresses,
            transports: raop.and_then(|r| r.transports.clone()),
            status_flags: airplay.and_then(|a| a.status_flags).or_else(|| raop.and_then(|r| r.status_flags)),
            metadata: raop.map(|r| r.metadata.clone()).unwrap_or_default(),
            instance: raop.map(|r| r.fullname.clone()),
            newcomer: false,
        },
        firmware: announced_firmware(
            airplay.map(|a| &a.software),
            &raop
                .map(|r| {
                    let get = |k: &str| r.txt.iter().find(|(key, _)| key.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone());
                    software_of(get, RAOP_SOFTWARE_KEYS)
                })
                .unwrap_or_default(),
        ),
    })
}

/// What a receiver says about its software: its OS version, its AirPlay
/// version and a firmware version, each where it announces one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Software {
    os: Option<String>,
    airplay: Option<String>,
    firmware: Option<String>,
}

/// The TXT keys that carry [`Software`]'s three parts, in `_airplay._tcp`
/// and in `_raop._tcp`.
const AIRPLAY_SOFTWARE_KEYS: [&str; 3] = ["osvers", "srcvers", "fv"];
const RAOP_SOFTWARE_KEYS: [&str; 3] = ["ov", "vs", "fv"];

/// Most characters kept of one announced version.
const SOFTWARE_VALUE_CHARS: usize = 32;

/// [`Software`] from a TXT record, read through `get` with `keys`. Values
/// come off the network: only version characters are kept, cut short.
fn software_of(get: impl Fn(&str) -> Option<String>, keys: [&str; 3]) -> Software {
    let clean = |v: Option<String>| -> Option<String> {
        let v: String = v?
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
            .take(SOFTWARE_VALUE_CHARS)
            .collect();
        (!v.is_empty()).then_some(v)
    };
    Software { os: clean(get(keys[0])), airplay: clean(get(keys[1])), firmware: clean(get(keys[2])) }
}

/// One line for what a receiver announces about its software, each part
/// from `_airplay._tcp` where it says, else from `_raop._tcp`:
/// `os=27.2 airplay=1005.13.2 fw=p20.1`, the parts it announces only;
/// `None` when it announces none. The two records needn't carry the same
/// parts, so one firmware gives a line with more or fewer parts depending
/// on which records were read: lines are compared with
/// `record::same_firmware`, which takes a part only one of them names as
/// unknown, not as another firmware.
fn announced_firmware(airplay: Option<&Software>, raop: &Software) -> Option<String> {
    let empty = Software::default();
    let airplay = airplay.unwrap_or(&empty);
    let parts: Vec<String> = [
        ("os", airplay.os.as_ref().or(raop.os.as_ref())),
        ("airplay", airplay.airplay.as_ref().or(raop.airplay.as_ref())),
        ("fw", airplay.firmware.as_ref().or(raop.firmware.as_ref())),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| format!("{k}={v}")))
    .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Browse both `_raop._tcp` and `_airplay._tcp` on a caller-built daemon
/// (one whose interface selection the caller controls); a consumer
/// thread per service keeps the corresponding map fresh. Consumers exit
/// when the daemon shuts down.
pub fn spawn_airplay_discovery_on(
    state: Arc<AirPlayDiscoveryState>,
    daemon: ServiceDaemon,
) -> Result<()> {
    info!("AirPlay discovery: browsing {} + {}", RAOP_SERVICE, AIRPLAY_SERVICE);

    for service in [RAOP_SERVICE, AIRPLAY_SERVICE] {
        let receiver = daemon
            .browse_with_txt(service, service == AIRPLAY_SERVICE)
            .map_err(|e| anyhow::anyhow!("mdns browse {}: {}", service, e))?;
        let state = state.clone();
        // Each consumer holds its own clone of the daemon handle so the
        // background daemon thread stays alive as long as either consumer
        // is running.
        let daemon = daemon.clone();
        thread::Builder::new()
            .name(format!("stream-to-speaker-airplay-mdns:{}", service))
            .spawn(move || {
                let _daemon_keepalive = daemon;
                loop {
                    match receiver.recv_timeout(Duration::from_secs(60)) {
                        Ok(ServiceEvent::ServiceResolved(info)) => {
                            ingest_resolution(&state, service, &info);
                        }
                        Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                            ingest_removal(&state, service, &fullname);
                        }
                        Ok(_) => { /* SearchStarted / ServiceFound / etc. */ }
                        Err(flume::RecvTimeoutError::Timeout) => {}
                        Err(flume::RecvTimeoutError::Disconnected) => {
                            warn!("AirPlay mDNS daemon disconnected ({}); discovery stops", service);
                            return;
                        }
                    }
                }
            })?;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// Resolution ingestion
// -----------------------------------------------------------------------------

/// A goodbye (or expiry) of one instance.
fn ingest_removal(state: &AirPlayDiscoveryState, service: &str, fullname: &str) {
    let fullname = &*mdns_sd::unescape_name(fullname);
    debug!("AirPlay removed ({}): {}", service, fullname);
    if service == RAOP_SERVICE {
        state.remove_raop_instance(fullname);
    } else {
        state.remove_airplay_instance(fullname);
    }
}

fn ingest_resolution(state: &AirPlayDiscoveryState, service: &str, info: &ServiceInfo) {
    // The name as people read it: discovery marks a dot inside a label.
    let fullname = &*mdns_sd::unescape_name(info.get_fullname());
    let addresses = v4_addresses(info);
    let txt = info.get_properties();
    report_refused(state, &state.lan.get(), fullname, &addresses);

    if service == RAOP_SERVICE {
        // Service name: "<MAC>@<FriendlyName>._raop._tcp.local."
        let Some((mac, friendly)) = split_raop_name(fullname) else {
            debug!("AirPlay RAOP: can't parse name {}", fullname);
            return;
        };
        let r = RaopInfo {
            fullname: fullname.to_ascii_lowercase(),
            metadata: read_txt_int_list(txt, "md"),
            mac,
            // An empty `tp` says nothing, like none.
            transports: read_txt_string(txt, "tp")
                .map(|tp| tp.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect::<Vec<_>>())
                .filter(|tp| !tp.is_empty()),
            friendly_name: friendly,
            txt: txt
                .iter()
                .map(|p| (p.key().to_string(), p.val().map(|v| String::from_utf8_lossy(v).into_owned()).unwrap_or_default()))
                .collect(),
            addresses,
            first_seen: 0,
            port: info.get_port(),
            encryption_types: read_txt_int_list(txt, "et"),
            codecs: read_txt_int_list(txt, "cn"),
            password_protected: read_txt_bool(txt, "pw"),
            encryption_key_required: read_txt_bool(txt, "ek"),
            model: read_txt_string(txt, "am"),
            status_flags: read_txt_string(txt, "sf").and_then(|v| parse_flags(&v)),
        };
        debug!(
            "AirPlay RAOP resolved: {} @ {:?}:{} et={:?} cn={:?}",
            r.friendly_name, r.addresses, r.port, r.encryption_types, r.codecs
        );
        state.upsert_raop(r);
    } else {
        // _airplay._tcp: MAC is in the `deviceid` TXT key; the service
        // instance name is the friendly name.
        let Some(mac) = read_txt_string(txt, "deviceid").map(|s| normalise_mac(&s)) else {
            debug!("AirPlay v2: no deviceid in {}", fullname);
            return;
        };
        let a = AirPlayInfo {
            manufacturer: read_txt_string(txt, "manufacturer"),
            status_flags: read_txt_string(txt, "flags").and_then(|v| parse_flags(&v)),
            friendly_name: airplay_instance_name(fullname),
            addresses,
            port: info.get_port(),
            features: read_features(txt),
            pk: read_txt_string(txt, "pk"),
            model: read_txt_string(txt, "model"),
            group: group_txt(
                read_txt_string(txt, "tsid").as_deref(),
                read_txt_string(txt, "gpn"),
                read_txt_bool(txt, "igl"),
            ),
            software: software_of(|k| read_txt_string(txt, k), AIRPLAY_SOFTWARE_KEYS),
        };
        debug!(
            "AirPlay v2 resolved: {} @ {:?}:{} ft={:?} model={:?} group={:?}",
            a.friendly_name, a.addresses, a.port, a.features, a.model, a.group
        );
        state.upsert_airplay(mac, fullname, a);
    }
}

// -----------------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------------

/// Say why an announcement whose addresses this app won't contact (see
/// [`may_contact`]) isn't listed: once per instance at info level, later
/// at debug (as UPnP discovery reports a refused address). An
/// announcement with some addresses left says nothing.
fn report_refused(state: &AirPlayDiscoveryState, lan: &LanTargets, fullname: &str, addresses: &[IpAddr]) {
    if addresses.iter().any(|a| may_contact(*a, lan)) {
        return;
    }
    let reasons: Vec<String> = addresses
        .iter()
        .map(|a| match lan.refusal(crate::stream_gate::canonical_ip(*a)) {
            Some(why) => format!("{} ({})", a, why),
            None => format!("{} (an IPv6 address)", a),
        })
        .collect();
    let hint = addresses
        .iter()
        .find_map(|a| lan.refusal(crate::stream_gate::canonical_ip(*a)).and_then(|why| why.hint()));
    let name = crate::discovery_net::shown(fullname);
    state.reported.once(&format!("airplay:{}", fullname.to_ascii_lowercase()), || {
        format!(
            "AirPlay: not listing {}: not contacting it at {}.{}",
            name,
            if reasons.is_empty() { "no address".to_string() } else { reasons.join(", ") },
            hint.map(|h| format!(" {}", h)).unwrap_or_default()
        )
    });
}

/// The instance's IPv4 addresses, sorted (the order is chosen on read,
/// see [`order_addresses`]).
fn v4_addresses(info: &ServiceInfo) -> Vec<IpAddr> {
    let mut v: Vec<IpAddr> = info.get_addresses_v4().into_iter().map(|a| IpAddr::V4(*a)).collect();
    v.sort();
    v
}

/// Normalise a MAC to upper-case hex with no separators so the `deviceid`
/// form (`B8:E9:37:35:AC:11`) and the RAOP-name form (`B8E93735AC11`)
/// correlate.
fn normalise_mac(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_uppercase()
}

/// Split `<MAC>@<FriendlyName>._raop._tcp.local.` → (normalised MAC, name).
fn split_raop_name(fullname: &str) -> Option<(String, String)> {
    let trimmed = fullname
        .strip_suffix(&format!(".{}", RAOP_SERVICE))
        .or_else(|| fullname.strip_suffix(RAOP_SERVICE))
        .unwrap_or(fullname);
    let (mac, friendly) = trimmed.split_once('@')?;
    let mac = normalise_mac(mac);
    let friendly = friendly.trim().to_string();
    if mac.is_empty() || friendly.is_empty() {
        return None;
    }
    Some((mac, friendly))
}

/// Extract the instance (friendly) name from an `_airplay._tcp` fullname.
fn airplay_instance_name(fullname: &str) -> String {
    fullname
        .strip_suffix(&format!(".{}", AIRPLAY_SERVICE))
        .or_else(|| fullname.strip_suffix(AIRPLAY_SERVICE))
        .unwrap_or(fullname)
        .trim_end_matches('.')
        .to_string()
}

/// Group keys from TXT. An empty or all-zero `tsid` means "no group".
fn group_txt(tsid: Option<&str>, name: Option<String>, leader: bool) -> Option<GroupTxt> {
    let tsid = tsid?.trim().to_ascii_lowercase();
    if tsid.is_empty() || tsid.chars().all(|c| c == '0' || c == '-') {
        return None;
    }
    Some(GroupTxt { tsid, name: name.map(|n| n.trim().to_string()), leader })
}

fn read_txt_string(txt: &TxtProperties, key: &str) -> Option<String> {
    txt.get_property_val_str(key).map(|s| s.to_string())
}

fn read_txt_bool(txt: &TxtProperties, key: &str) -> bool {
    match read_txt_string(txt, key) {
        Some(s) => {
            let s = s.to_ascii_lowercase();
            s == "true" || s == "1" || s == "yes"
        }
        None => false,
    }
}

/// Parse a TXT field whose value is a comma-separated integer list
/// (`cn=0,1,3` → `[0, 1, 3]`). Returns an empty vec on absence.
fn read_txt_int_list(txt: &TxtProperties, key: &str) -> Vec<u8> {
    match read_txt_string(txt, key) {
        Some(s) => s
            .split(',')
            .filter_map(|p| p.trim().parse::<u8>().ok())
            .collect(),
        None => Vec::new(),
    }
}

/// Parse the 64-bit `features` / `ft` flag word. AirPlay advertises it
/// either as a single value (`0x445F8A00`) or — very commonly — as two
/// comma-separated 32-bit halves, low first: `0x445F8A00,0x1C340`
/// → `(high << 32) | low`. Decimal is also accepted.
fn read_features(txt: &TxtProperties) -> Option<u64> {
    parse_features(&read_txt_string(txt, "features").or_else(|| read_txt_string(txt, "ft"))?)
}

/// A status flag word (`flags`, `sf`): hex with `0x`, else decimal.
fn parse_flags(raw: &str) -> Option<u32> {
    let raw = raw.trim();
    match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => raw.parse().ok(),
    }
}

/// The flag word of a `features` / `ft` value (see [`read_features`]).
fn parse_features(raw: &str) -> Option<u64> {
    let parts: Vec<&str> = raw.split(',').map(|p| p.trim()).collect();
    let parse = |s: &str| -> Option<u64> {
        let s = s.trim();
        if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            u64::from_str_radix(hex, 16).ok()
        } else {
            s.parse::<u64>().ok().or_else(|| u64::from_str_radix(s, 16).ok())
        }
    };
    match parts.as_slice() {
        [single] => parse(single),
        [low, high, ..] => {
            let low = parse(low)?;
            let high = parse(high)?;
            Some((high << 32) | (low & 0xFFFF_FFFF))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderer(model: Option<&str>, et: Vec<u8>, ft: Option<u64>, raop_port: u16, ap_port: Option<u16>) -> AirPlayRenderer {
        AirPlayRenderer {
            friendly_name: "Test".into(),
            mac_id: "AABBCCDDEEFF".into(),
            ip: "192.168.1.5".parse().unwrap(),
            port: raop_port,
            airplay_port: ap_port,
            encryption_types: et,
            codecs: vec![1],
            password_protected: false,
            encryption_key_required: false,
            features: ft,
            pk: None,
            model: model.map(|s| s.to_string()),
            group: None,
            pair: None,
            raop: RaopDetails::default(),
            firmware: None,
        }
    }

    const HOMEPOD_FT: u64 = FEAT_AUDIO | FEAT_PTP | FEAT_TRANSIENT_PAIRING | FEAT_HK_PAIRING;

    fn pod(mac: &str, tsid: Option<&str>, leader: bool, gpn: Option<&str>) -> AirPlayRenderer {
        let mut r = renderer(Some("AudioAccessory5,1"), vec![0], Some(HOMEPOD_FT), 7000, Some(7000));
        r.mac_id = mac.into();
        r.friendly_name = format!("Pod {mac}");
        r.group = tsid.and_then(|t| group_txt(Some(t), gpn.map(String::from), leader));
        r
    }

    fn memory(entries: &[(&str, &[&str])]) -> BTreeMap<String, RememberedPair> {
        entries
            .iter()
            .map(|(t, macs)| (t.to_ascii_lowercase(), RememberedPair { members: macs.iter().map(|m| m.to_string()).collect(), last_seen: crate::watcher::unix_now() }))
            .collect()
    }

    #[test]
    fn pair_launch_waits_for_members() {
        let mem = memory(&[("t1", &["AA", "BB"])]);
        let both = fold_pairs(vec![pod("AA", Some("t1"), true, None), pod("BB", Some("t1"), false, None)], &mem);
        let one = fold_pairs(vec![pod("AA", Some("t1"), true, None)], &mem);
        assert_eq!(pair_launch_step("airplay:AA", Some(&both[0])), PairLaunch::Ready("airplay:pair:t1".into()));
        assert_eq!(pair_launch_step("airplay:pair:t1", Some(&one[0])), PairLaunch::Wait);
        assert_eq!(pair_launch_step("airplay:pair:t1", None), PairLaunch::Wait);
        // A HomePod with a group id, partner not yet seen.
        assert_eq!(pair_launch_step("airplay:AA", Some(&pod("AA", Some("t1"), true, None))), PairLaunch::Wait);
        assert_eq!(pair_launch_step("airplay:CC", Some(&pod("CC", None, false, None))), PairLaunch::NotAPair);
        assert_eq!(pair_launch_step("airplay:ZZ", None), PairLaunch::NotAPair);
    }

    #[test]
    fn group_txt_normalises_and_ignores_empty() {
        assert_eq!(group_txt(Some(" ABC-1 "), None, true).unwrap().tsid, "abc-1");
        assert!(group_txt(Some(""), None, false).is_none());
        assert!(group_txt(Some("00000000-0000"), None, false).is_none());
        assert!(group_txt(None, None, false).is_none());
    }

    #[test]
    fn pair_folds_into_one_entry_with_leader_first() {
        let singles = vec![
            pod("AA", Some("T1"), false, Some("Living Room")),
            pod("BB", Some("T1"), true, Some("Living Room")),
            pod("CC", Some("T9"), false, None), // single device with its own tsid
        ];
        let v = fold_pairs(singles, &memory(&[("T1", &["AA", "BB"]), ("T9", &["CC"])]));
        assert_eq!(v.len(), 2);
        let pair = v.iter().find(|r| r.pair.is_some()).unwrap();
        assert_eq!(pair.stable_id(), "airplay:pair:t1");
        assert_eq!(pair.friendly_name, "Living Room");
        let p = pair.pair.as_ref().unwrap();
        assert_eq!(p.members[0].mac_id, "BB"); // igl=1 leads
        assert!(p.is_complete());
        assert_eq!(pair.transport(), Some(Transport::AirPlay2));
        assert!(v.iter().any(|r| r.stable_id() == "airplay:CC"));
    }

    #[test]
    fn incomplete_pair_stays_listed_but_unplayable() {
        let v = fold_pairs(vec![pod("AA", Some("t1"), false, None)], &memory(&[("t1", &["AA", "BB"])]));
        assert_eq!(v.len(), 1);
        let p = v[0].pair.as_ref().unwrap();
        assert_eq!((p.members.len(), p.expected), (1, 2));
        assert!(!p.is_complete());
        assert_eq!(v[0].transport(), None);
        // No gpn: named after the member present.
        assert_eq!(v[0].friendly_name, "Pod AA");
    }

    /// A pair seen in an earlier run is a pair from the start: with one of
    /// its HomePods announced it is one entry, 1 of 2; and the pairs seen
    /// are there to keep for the next run.
    #[test]
    fn a_pair_seen_before_is_a_pair_while_a_homepod_is_away() {
        let state = AirPlayDiscoveryState::with_lan(LanTargets::from_networks([("10.0.0.1".parse().unwrap(), 24)]));
        let earlier = memory(&[("t1", &["AA", "BB"])]);
        state.remember_pairs(&earlier);
        let info = AirPlayInfo {
            friendly_name: "x".into(),
            addresses: vec!["10.0.0.2".parse().unwrap()],
            port: 7000,
            features: Some(HOMEPOD_FT),
            pk: None,
            model: Some("AudioAccessory5,1".into()),
            group: group_txt(Some("t1"), Some("Pair".into()), true),
            status_flags: None,
            manufacturer: None,
            software: Software::default(),
        };
        state.upsert_airplay("AA".into(), "a._airplay._tcp.local.", info);
        let v = state.renderers();
        assert_eq!(v.len(), 1);
        let p = v[0].pair.as_ref().expect("still a pair");
        assert_eq!((p.members.len(), p.expected), (1, 2));
        assert_eq!(state.pair_memory()["t1"].members, earlier["t1"].members);
    }

    #[test]
    fn a_replacement_needs_one_present_member_and_keeps_its_place_after_restart() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        state.remember_pairs(&memory(&[("pair", &["AA", "BB"])]));
        let announce = |state: &AirPlayDiscoveryState, mac: &str| {
            state.upsert_airplay(mac.into(), mac, AirPlayInfo {
                friendly_name: mac.into(), addresses: vec![ip("192.168.1.5")], port: 7000,
                features: Some(HOMEPOD_FT), model: Some("AudioAccessory5,1".into()),
                group: group_txt(Some("pair"), Some("Bedroom".into()), false), ..Default::default()
            });
        };
        announce(&state, "CC");
        assert!(state.find_by_id("airplay:pair:pair").is_none());
        assert!(state.find_by_id("airplay:CC").unwrap().pair.is_none());
        announce(&state, "AA");
        let pair = state.find_by_id("airplay:CC").unwrap();
        assert_eq!(pair.stable_id(), "airplay:pair:pair");
        assert!(pair.pair.unwrap().is_complete());
        let saved = state.pair_memory();
        let next = AirPlayDiscoveryState::with_lan(home_lan());
        next.remember_pairs(&saved);
        announce(&next, "AA");
        announce(&next, "CC");
        announce(&next, "BB");
        assert_eq!(next.pair_memory()["pair"].members, saved["pair"].members);
        assert_eq!(next.renderers().len(), 2);
        assert!(next.find_by_id("airplay:BB").unwrap().pair.is_none());
        let still_here = raop_info("AA@Pod", "192.168.1.5", &[]);
        ingest_resolution(&next, RAOP_SERVICE, &still_here);
        next.remove_airplay_instance("AA");
        assert!(next.find_by_id("airplay:BB").unwrap().pair.is_none());
        ingest_removal(&next, RAOP_SERVICE, still_here.get_fullname());
        assert_eq!(next.find_by_id("airplay:BB").unwrap().stable_id(), "airplay:pair:pair");

        next.clear();
        announce(&next, "DD");
        announce(&next, "EE");
        assert!(next.find_by_id("airplay:pair:pair").is_none());
        next.pair_members.lock().unwrap().get_mut("pair").unwrap().last_seen = crate::watcher::unix_now() - PAIR_RETENTION_SECS;
        let current = next.pair_memory();
        assert_eq!(current["pair"].members.iter().map(String::as_str).collect::<Vec<_>>(), ["DD", "EE"]);
    }

    #[test]
    fn a_speaker_with_a_dot_in_its_name_is_shown_and_removed_by_that_name() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        // As discovery hands it over: the dot inside the label is marked.
        let info = raop_info(r"B8E93735AC11@Dr\. Who's room", "192.168.1.65", &[]);
        ingest_resolution(&state, RAOP_SERVICE, &info);
        let listed = state.renderers();
        assert_eq!(listed.iter().map(|r| r.friendly_name.as_str()).collect::<Vec<_>>(), ["Dr. Who's room"]);
        assert_eq!(listed[0].raop.instance.as_deref(), Some("b8e93735ac11@dr. who's room._raop._tcp.local."));
        ingest_removal(&state, RAOP_SERVICE, info.get_fullname());
        assert!(state.renderers().is_empty());
    }

    #[test]
    fn saving_settings_dates_legacy_pairs_and_drops_pairs_unseen_for_ninety_days() {
        let mut cfg: crate::user_config::UserConfig = serde_json::from_value(serde_json::json!({
            "homepod_pairs": { "room": ["AA", "BB"], "gone": ["CC", "DD"] }
        })).unwrap();
        let now = crate::watcher::unix_now();
        let gone = cfg.homepod_pairs.get_mut("gone").unwrap();
        gone.last_seen = now - PAIR_RETENTION_SECS;
        assert!(gone.recent(now - 1));
        assert!(!gone.recent(now));
        let saved = serde_json::to_value(&cfg).unwrap();
        assert!(saved["homepod_pairs"].get("gone").is_none());
        let restored: crate::user_config::UserConfig = serde_json::from_value(saved).unwrap();
        assert_eq!(restored.homepod_pairs["room"], cfg.homepod_pairs["room"]);
        assert!(restored.homepod_pairs["room"].recent(now));
    }

    #[test]
    fn member_id_resolves_to_pair_and_membership_follows_tsid() {
        let state = AirPlayDiscoveryState::with_lan(LanTargets::from_networks([("10.0.0.1".parse().unwrap(), 24)]));
        let info = |tsid: &str, leader: bool| AirPlayInfo {
            friendly_name: "x".into(),
            addresses: vec!["10.0.0.2".parse().unwrap()],
            port: 7000,
            features: Some(HOMEPOD_FT),
            pk: None,
            model: Some("AudioAccessory5,1".into()),
            group: group_txt(Some(tsid), Some("Pair".into()), leader),
            status_flags: None,
            manufacturer: None,
            software: Software::default(),
        };
        state.upsert_airplay("AA".into(), "a._airplay._tcp.local.", info("t1", true));
        state.upsert_airplay("BB".into(), "b._airplay._tcp.local.", info("t1", false));
        assert_eq!(state.renderers().len(), 1);
        assert_eq!(state.find_by_id("airplay:BB").unwrap().stable_id(), "airplay:pair:t1");
        // A third HomePod claiming the group stays outside its playback list.
        state.upsert_airplay("XX".into(), "third.local.", info("t1", true));
        let pair = state.find_by_id("airplay:pair:t1").unwrap().pair.unwrap();
        assert!(pair.is_complete());
        assert_eq!(pair.members.iter().map(|m| m.mac_id.as_str()).collect::<Vec<_>>(), ["AA", "BB"]);
        state.remove_airplay_instance("third.local.");
        assert!(state.find_by_id("airplay:pair:t1").unwrap().pair.unwrap().is_complete());
        // Member goes offline: still one entry, 1 of 2.
        state.remove_airplay_instance("b._airplay._tcp.local.");
        let v = state.renderers();
        assert_eq!(v.len(), 1);
        assert!(!v[0].pair.as_ref().unwrap().is_complete());
        // A late removal of a device's previous instance name doesn't
        // evict its current record.
        state.upsert_airplay("BB".into(), "b2._airplay._tcp.local.", info("t1", false));
        state.upsert_airplay("BB".into(), "b3._airplay._tcp.local.", info("t1", false));
        state.remove_airplay_instance("b2._airplay._tcp.local.");
        assert!(state.renderers()[0].pair.as_ref().unwrap().is_complete());
        // Other receivers sharing a tsid are never folded, and a removal
        // never evicts their record.
        let mut other = info("t3", false);
        other.model = Some("Speaker1,1".into());
        state.upsert_airplay("CC".into(), "c._airplay._tcp.local.", other.clone());
        state.upsert_airplay("DD".into(), "d._airplay._tcp.local.", other);
        assert!(state.find_by_id("airplay:CC").unwrap().pair.is_none());
        state.remove_airplay_instance("c._airplay._tcp.local.");
        assert!(state.find_by_id("airplay:CC").unwrap().features.is_some());
        // Unpaired (new tsid): back to two single devices.
        state.upsert_airplay("BB".into(), "b._airplay._tcp.local.", info("t2", true));
        assert_eq!(state.renderers().iter().filter(|r| r.pair.is_none()).count(), 4);
    }

    fn raop_info(instance: &str, addrs: &str, txt: &[(&str, &str)]) -> ServiceInfo {
        ServiceInfo::new(RAOP_SERVICE, instance, "speaker.local.", addrs, 5000, txt).unwrap()
    }

    #[test]
    fn sonos_family_uses_either_manufacturer_record_and_the_announced_model() {
        use crate::delay::{engine::airplay_family, Family};
        let id = "airplay:AABBCCDDEE10";
        for (model, raop_maker, ap_maker) in [
            ("Unlisted", "Sonos", ""), ("Unlisted", "", "Sonos, Inc."),
            ("Sonos New Model", "", ""), ("Beam", "", ""), ("Arc", "", ""),
            ("Five", "", ""), ("Move 2", "", ""), ("Roam SL", "", ""), ("Era 300", "", ""),
        ] {
            let state = AirPlayDiscoveryState::with_lan(home_lan());
            let raop = raop_info("AABBCCDDEE10@Den", "192.168.1.30", &[("am", model), ("manufacturer", raop_maker)]);
            let ap = ServiceInfo::new(AIRPLAY_SERVICE, "Den", "speaker.local.", "192.168.1.30", 7000,
                &[("deviceid", "AA:BB:CC:DD:EE:10"), ("model", "Audio"), ("manufacturer", ap_maker)][..]).unwrap();
            ingest_resolution(&state, RAOP_SERVICE, &raop);
            ingest_resolution(&state, AIRPLAY_SERVICE, &ap);
            assert_eq!(airplay_family(&state.find_by_id(id).unwrap()), Family::Sonos);
        }
    }

    /// The announcement's status flag that another device sends to the
    /// receiver counts: set, it is playing something else; cleared in a
    /// later announcement, it isn't any more. `_airplay._tcp`'s `flags`
    /// wins over `_raop._tcp`'s `sf`.
    #[test]
    fn the_busy_flag_of_an_airplay_announcement_counts() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        let id = "airplay:AABBCCDDEE10";
        let raop = |sf: &str| raop_info("AABBCCDDEE10@Office", "192.168.1.30", &[("et", "0"), ("cn", "1"), ("sf", sf)]);
        // An idle Apple TV and one that receives (example values of the
        // same description of the protocol).
        ingest_resolution(&state, RAOP_SERVICE, &raop("0x10644"));
        assert!(!state.find_by_id(id).unwrap().another_device_sending());
        ingest_resolution(&state, RAOP_SERVICE, &raop("0x30e44"));
        assert!(state.find_by_id(id).unwrap().another_device_sending());
        ingest_resolution(&state, RAOP_SERVICE, &raop("0x4"));
        assert!(!state.find_by_id(id).unwrap().another_device_sending());
        ingest_resolution(&state, RAOP_SERVICE, &raop("not a number"));
        assert!(!state.find_by_id(id).unwrap().another_device_sending());
        let airplay = |flags: &str| {
            ServiceInfo::new(
                AIRPLAY_SERVICE,
                "Office",
                "office.local.",
                "192.168.1.30",
                7000,
                &[("deviceid", "AA:BB:CC:DD:EE:10"), ("features", "0x5A7FFFF7,0x1E"), ("flags", flags)][..],
            )
            .unwrap()
        };
        ingest_resolution(&state, AIRPLAY_SERVICE, &airplay("0x20044"));
        assert!(state.find_by_id(id).unwrap().another_device_sending());
        ingest_resolution(&state, AIRPLAY_SERVICE, &airplay("0x44"));
        ingest_resolution(&state, RAOP_SERVICE, &raop("0x30e44"));
        assert!(!state.find_by_id(id).unwrap().another_device_sending());
        assert_eq!(parse_flags("0x30e44"), Some(0x30e44));
        assert_eq!(parse_flags("4"), Some(4));
    }

    #[test]
    fn the_raop_txt_record_is_kept_for_the_log() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        let info = raop_info("AABBCCDDEEFF@Dock", "192.168.1.5", &[("et", "0,4"), ("cn", "0,1"), ("am", "Dock\n1")]);
        ingest_resolution(&state, RAOP_SERVICE, &info);
        let r = state.find_by_id("airplay:AABBCCDDEEFF").unwrap();
        let mut txt = r.raop.txt.clone();
        txt.sort();
        assert_eq!(txt, [("am".to_string(), "Dock\n1".to_string()), ("cn".into(), "0,1".into()), ("et".into(), "0,4".into())]);
        // Quoted and escaped, so a value can't break the log line.
        assert!(r.raop.txt_line().contains(r#"am="Dock\n1""#), "{}", r.raop.txt_line());
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn home_lan() -> LanTargets {
        LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)])
    }

    /// The addresses a connect tries: those it may contact, worked address
    /// first, then this PC's subnets, then others, then link-local, in a
    /// fixed order whatever order they were announced in.
    #[test]
    fn addresses_are_ordered_whatever_order_they_come_in() {
        let lan = home_lan();
        let want = vec![ip("192.168.1.65"), ip("10.0.0.9"), ip("169.254.248.229")];
        let never = [
            ip("0.0.0.0"),
            ip("224.0.0.251"),
            ip("255.255.255.255"),
            ip("192.168.1.255"),
            ip("192.168.1.0"),
            ip("127.0.0.1"),
            ip("192.168.1.10"),
        ];
        for rot in 0..want.len() {
            let mut given = want.clone();
            given.rotate_left(rot);
            given.extend(never);
            given.rotate_left(rot);
            assert_eq!(order_addresses(&given, None, &lan), want, "{given:?}");
        }
        // The address that last carried a session goes first.
        assert_eq!(order_addresses(&want, Some(ip("10.0.0.9")), &lan)[0], ip("10.0.0.9"));
        // Link-local stays, also without a link-local adapter.
        assert_eq!(order_addresses(&[ip("169.254.248.229")], None, &lan), [ip("169.254.248.229")]);
    }

    /// This PC and what is no device's address are never candidates, in
    /// either address family; IPv6 isn't used at all.
    #[test]
    fn this_pc_and_non_addresses_are_never_candidates() {
        let lan = home_lan();
        for a in [
            "::1",
            "::",
            "ff02::fb",
            "::ffff:127.0.0.1",
            "::ffff:0.0.0.0",
            "::ffff:192.168.1.10",
            "::ffff:224.0.0.251",
            "127.0.0.1",
            "127.1.2.3",
            "192.168.1.10",
            "0.0.0.0",
            "255.255.255.255",
            "2001:db8::1",
            "fe80::1",
        ] {
            assert!(!may_contact(ip(a), &lan), "{a}");
        }
        for a in ["192.168.1.65", "10.20.0.5", "169.254.9.9", "::ffff:192.168.1.65"] {
            assert!(may_contact(ip(a), &lan), "{a}");
        }
    }

    /// Through the real resolution path: an AirPort Express announcing a
    /// link-local address next to its DHCP one is reached at the DHCP one,
    /// on every resolution (the announced set has no order of its own).
    #[test]
    fn a_receiver_with_a_link_local_address_is_listed_at_its_routable_one() {
        for _ in 0..20 {
            let state = AirPlayDiscoveryState::with_lan(home_lan());
            let info = raop_info("AABBCCDDEEFF@Express", "169.254.248.229,192.168.1.65", &[("et", "0,1"), ("cn", "0,1")]);
            ingest_resolution(&state, RAOP_SERVICE, &info);
            let r = state.find_by_id("airplay:AABBCCDDEEFF").unwrap();
            assert_eq!(r.ip, ip("192.168.1.65"));
            assert_eq!(r.raop.addresses, [ip("192.168.1.65"), ip("169.254.248.229")]);
        }
    }

    /// A speaker outside this PC's subnets (another VLAN, through an mDNS
    /// repeater) is listed and reached at its address; with one on- and
    /// one off-subnet address, the on-subnet one first; one that announces
    /// this PC's address next to a real one is tried at the real one only;
    /// one that announces only this PC (its own address, loopback) or no
    /// device's address isn't listed.
    #[test]
    fn receivers_are_listed_at_the_addresses_a_connect_may_go_to() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        let txt = &[("et", "0"), ("cn", "1")];
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE01@Vlan", "10.20.0.5", txt));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE02@Here", "192.168.1.10", txt));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE03@Loop", "127.0.0.1", txt));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE04@Both", "10.20.0.6,192.168.1.66", txt));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE05@Nowhere", "224.0.0.251", txt));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE06@Mixed", "192.168.1.10,192.168.1.67", txt));
        let at = |id: &str| state.find_by_id(id).map(|r| (r.ip, r.raop.addresses.clone()));
        assert_eq!(at("airplay:AABBCCDDEE01"), Some((ip("10.20.0.5"), vec![ip("10.20.0.5")])));
        assert_eq!(at("airplay:AABBCCDDEE02"), None);
        assert_eq!(at("airplay:AABBCCDDEE03"), None);
        assert_eq!(at("airplay:AABBCCDDEE04"), Some((ip("192.168.1.66"), vec![ip("192.168.1.66"), ip("10.20.0.6")])));
        assert_eq!(at("airplay:AABBCCDDEE05"), None);
        assert_eq!(at("airplay:AABBCCDDEE06"), Some((ip("192.168.1.67"), vec![ip("192.168.1.67")])));
        assert_eq!(state.renderers().len(), 3);
        // Each instance not listed is reported once.
        assert_eq!(state.reported.len(), 3);
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE03@Loop", "127.0.0.1", txt));
        assert_eq!(state.reported.len(), 3);
    }

    const TXT: [(&str, &str); 2] = [("et", "0,1"), ("cn", "0,1")];

    fn conflict_state() -> AirPlayDiscoveryState {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("B8E93735AC11@Kitchen", "192.168.1.65", &TXT));
        // Another host claims the MAC, at the receiver's own address and
        // one more, with its own port and TXT.
        let fake = ServiceInfo::new(RAOP_SERVICE, "B8E93735AC11@Kitchen 2", "evil.local.", "192.168.1.65,192.168.1.66", 6666, &[("et", "1"), ("cn", "1"), ("md", "0")][..]).unwrap();
        ingest_resolution(&state, RAOP_SERVICE, &fake);
        state
    }

    const NEWCOMER: &str = "airplay:B8E93735AC11/b8e93735ac11@kitchen 2._raop._tcp.local.";

    /// A second instance claiming a receiver's MAC is never merged into
    /// it, even with an address list that includes the receiver's own:
    /// both are listed and marked, and the newcomer's port, TXT and
    /// addresses never reach the incumbent's entry.
    #[test]
    fn a_second_instance_claiming_a_mac_never_merges_into_it() {
        let state = conflict_state();
        let v = state.renderers();
        assert_eq!(v.len(), 2, "{v:?}");
        let kitchen = state.find_by_id("airplay:B8E93735AC11").expect("the incumbent keeps the plain id");
        assert_eq!(kitchen.friendly_name, "Kitchen (192.168.1.65)");
        assert_eq!((kitchen.port, kitchen.encryption_types.clone()), (5000, vec![0, 1]));
        assert_eq!(kitchen.raop.addresses, [ip("192.168.1.65")]);
        assert_eq!(kitchen.raop.txt.len(), 2);
        assert!(!kitchen.raop.newcomer);
        let other = state.find_by_id(NEWCOMER).expect("the newcomer is picked by its own id");
        assert_eq!(other.stable_id(), NEWCOMER);
        assert!(other.raop.newcomer);
        assert_eq!(other.port, 6666);
        // Its row says what it is, shows the address it doesn't share with
        // the speaker (and connects there first), and sits below the
        // speaker's row.
        assert_eq!(other.friendly_name, "Kitchen — another receiver with the same ID: Kitchen 2 (192.168.1.66)");
        assert_eq!((other.ip, other.raop.addresses.clone()), (ip("192.168.1.66"), vec![ip("192.168.1.66"), ip("192.168.1.65")]));
        let names: Vec<String> = v.iter().map(|r| r.friendly_name.clone()).collect();
        assert_eq!(names, [kitchen.friendly_name.clone(), other.friendly_name.clone()]);
    }

    /// A newcomer whose name sorts before the speaker's still sits below it,
    /// and one that shares every address shows that address.
    #[test]
    fn a_newcomers_row_sits_below_the_speaker() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("B8E93735AC11@Kitchen", "192.168.1.65", &TXT));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("B8E93735AC11@Attic", "192.168.1.65", &TXT));
        let names: Vec<String> = state.renderers().iter().map(|r| r.friendly_name.clone()).collect();
        assert_eq!(names, ["Kitchen (192.168.1.65)", "Kitchen — another receiver with the same ID: Attic (192.168.1.65)"]);
    }

    /// The incumbent is the instance known before the conflict began;
    /// a session on the newcomer, or a newer announcement from it,
    /// changes nothing.
    #[test]
    fn nothing_during_a_conflict_makes_the_newcomer_the_incumbent() {
        let state = conflict_state();
        state.note_session(&state.find_by_id(NEWCOMER).unwrap());
        let fake = ServiceInfo::new(RAOP_SERVICE, "B8E93735AC11@Kitchen 2", "evil.local.", "192.168.1.66", 6666, &[("et", "1")][..]).unwrap();
        ingest_resolution(&state, RAOP_SERVICE, &fake);
        let plain = state.find_by_id("airplay:B8E93735AC11").unwrap();
        assert_eq!((plain.port, plain.ip, plain.raop.newcomer), (5000, ip("192.168.1.65"), false));
        assert!(state.find_by_id(NEWCOMER).unwrap().raop.newcomer);
        assert_eq!(state.working_address("B8E93735AC11"), None, "a newcomer's session marks no address");
    }

    /// A newcomer claiming a stereo-pair member's MAC is never folded into
    /// the pair; a pair with a newcomer among its members would count as
    /// one.
    #[test]
    fn a_newcomer_is_never_folded_into_a_pair() {
        let mem = memory(&[("t1", &["AA", "BB"])]);
        let mut fake = pod("AA", Some("t1"), false, None);
        fake.raop.newcomer = true;
        fake.raop.instance = Some("aa@fake._raop._tcp.local.".into());
        let v = fold_pairs(vec![pod("AA", Some("t1"), true, None), pod("BB", Some("t1"), false, None), fake], &mem);
        assert_eq!(v.len(), 2, "{v:?}");
        let pair = v.iter().find(|r| r.pair.is_some()).unwrap();
        assert!(!pair.is_newcomer());
        assert_eq!(pair.pair.as_ref().unwrap().members.len(), 2);
        let single = v.iter().find(|r| r.pair.is_none()).unwrap();
        assert!(single.is_newcomer());

        let mut with_newcomer = pair.clone();
        if let Some(p) = with_newcomer.pair.as_mut() {
            p.members[1].raop.newcomer = true;
        }
        assert!(with_newcomer.is_newcomer());
    }

    /// When the incumbent goes, the conflict is over: the one left is an
    /// ordinary entry with the plain id (and so what is stored under it).
    #[test]
    fn when_the_incumbent_goes_the_other_one_is_the_speaker() {
        let state = conflict_state();
        ingest_removal(&state, RAOP_SERVICE, "B8E93735AC11@Kitchen._raop._tcp.local.");
        let v = state.renderers();
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].stable_id().as_str(), v[0].raop.newcomer, v[0].port), ("airplay:B8E93735AC11", false, 6666));
        // A pick made by its newcomer id still finds it.
        assert_eq!(state.find_by_id(NEWCOMER).unwrap().stable_id(), "airplay:B8E93735AC11");
    }

    /// A rename: both names announced for a while, then the old name's
    /// goodbye. It ends with one ordinary entry under the new name, also
    /// when the goodbye comes before the new name.
    #[test]
    fn a_rename_ends_with_one_unmarked_entry() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEEFF@Old", "192.168.1.65", &TXT));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEEFF@New", "192.168.1.65", &TXT));
        assert_eq!(state.renderers().len(), 2);
        ingest_removal(&state, RAOP_SERVICE, "AABBCCDDEEFF@Old._raop._tcp.local.");
        let v = state.renderers();
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].friendly_name.as_str(), v[0].stable_id().as_str(), v[0].raop.newcomer), ("New", "airplay:AABBCCDDEEFF", false));
        // A real goodbye (the device switched off) still removes it.
        ingest_removal(&state, RAOP_SERVICE, "aabbccddeeff@new._raop._tcp.local.");
        assert!(state.find_by_id("airplay:AABBCCDDEEFF").is_none());

        let state = AirPlayDiscoveryState::with_lan(home_lan());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEEFF@Old", "192.168.1.65", &TXT));
        ingest_removal(&state, RAOP_SERVICE, "AABBCCDDEEFF@Old._raop._tcp.local.");
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEEFF@New", "192.168.1.65", &TXT));
        let v = state.renderers();
        assert_eq!((v.len(), v[0].friendly_name.as_str(), v[0].raop.newcomer), (1, "New", false));
    }

    /// A flood of announcements is bounded: a few claims per identity, a
    /// few hundred instances in all, the first seen kept.
    #[test]
    fn a_flood_of_announcements_is_bounded() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("B8E93735AC11@Kitchen", "192.168.1.65", &TXT));
        for i in 0..20 {
            ingest_resolution(&state, RAOP_SERVICE, &raop_info(&format!("B8E93735AC11@Fake {i}"), "192.168.1.66", &TXT));
        }
        let claims = state.renderers().into_iter().filter(|r| r.mac_id == "B8E93735AC11").count();
        assert_eq!(claims, MAX_CLAIMS_PER_IDENTITY);
        assert_eq!(state.find_by_id("airplay:B8E93735AC11").unwrap().raop.instance.as_deref(), Some("b8e93735ac11@kitchen._raop._tcp.local."));
        for i in 0..(MAX_RAOP_INSTANCES + 50) {
            let mac = format!("{:012X}", i + 1);
            ingest_resolution(&state, RAOP_SERVICE, &raop_info(&format!("{mac}@S{i}"), "192.168.1.70", &TXT));
        }
        assert_eq!(state.raop.lock().unwrap().len(), MAX_RAOP_INSTANCES);
        // Instances already kept are still updated.
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("B8E93735AC11@Kitchen", "192.168.1.71", &TXT));
        assert_eq!(state.find_by_id("airplay:B8E93735AC11").unwrap().ip, ip("192.168.1.71"));
    }

    /// A newcomer's goodbye removes only the newcomer.
    #[test]
    fn a_newcomers_goodbye_leaves_the_incumbent() {
        let state = conflict_state();
        ingest_removal(&state, RAOP_SERVICE, "B8E93735AC11@Kitchen 2._raop._tcp.local.");
        let v = state.renderers();
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].friendly_name.as_str(), v[0].port, v[0].raop.newcomer), ("Kitchen", 5000, false));
    }

    /// A receiver whose address changed (its instance re-announced at a
    /// new address) just moves: no conflict, nothing to do.
    #[test]
    fn a_receiver_that_moved_keeps_working() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEEFF@Den", "192.168.1.65", &TXT));
        state.note_session(&state.find_by_id("airplay:AABBCCDDEEFF").unwrap());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEEFF@Den", "192.168.1.70", &TXT));
        let v = state.renderers();
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].ip, v[0].stable_id().as_str(), v[0].friendly_name.as_str()), (ip("192.168.1.70"), "airplay:AABBCCDDEEFF", "Den"));
    }

    /// In a conflict the `_airplay._tcp` half stays with the incumbent.
    #[test]
    fn in_a_conflict_the_airplay_2_half_stays_with_the_incumbent() {
        let state = conflict_state();
        let ap = ServiceInfo::new(AIRPLAY_SERVICE, "Kitchen", "kitchen.local.", "192.168.1.65", 7000, &[("deviceid", "B8:E9:37:35:AC:11"), ("features", "0x445F8A00,0x1C340")][..]).unwrap();
        ingest_resolution(&state, AIRPLAY_SERVICE, &ap);
        let kitchen = state.find_by_id("airplay:B8E93735AC11").unwrap();
        let other = state.find_by_id(NEWCOMER).unwrap();
        assert!(kitchen.features.is_some() && kitchen.airplay_port == Some(7000));
        assert!(other.features.is_none() && other.airplay_port.is_none());
    }

    #[test]
    fn the_txt_log_line_is_bounded() {
        let long = "x".repeat(5000);
        let d = RaopDetails { txt: (0..100).map(|i| (format!("k{i}"), long.clone())).collect(), ..Default::default() };
        let line = d.txt_line();
        assert!(line.len() < 6000, "{}", line.len());
        assert!(line.ends_with("(and 60 more)"));
    }

    #[test]
    fn normalise_mac_strips_separators_and_uppercases() {
        assert_eq!(normalise_mac("b8:e9:37:35:ac:11"), "B8E93735AC11");
        assert_eq!(normalise_mac("B8E93735AC11"), "B8E93735AC11");
    }

    #[test]
    fn features_single_and_split_hex() {
        assert_eq!(parse_features("0x40000200"), Some(0x40000200));
        assert_eq!(parse_features("0X40000200"), Some(0x40000200));
        // Two halves, low first.
        assert_eq!(parse_features("0x445F8A00,0x1C340"), Some((0x1C340u64 << 32) | 0x445F8A00));
        assert_eq!(parse_features(" 0x445F8A00 , 0x1C340 "), Some((0x1C340u64 << 32) | 0x445F8A00));
        // Decimal, and hex digits without a prefix.
        assert_eq!(parse_features("512"), Some(512));
        assert_eq!(parse_features("445F8A00"), Some(0x445F8A00));
        // Nothing usable.
        assert_eq!(parse_features(""), None);
        assert_eq!(parse_features("0x"), None);
        assert_eq!(parse_features("0x445F8A00,zz"), None);
        assert_eq!(parse_features("0x1FFFFFFFFFFFFFFFF"), None);
    }

    #[test]
    fn airport_express_is_legacy() {
        let r = renderer(Some("AirPort10,115"), vec![0, 1], None, 5000, None);
        assert!(r.supports_legacy_raop());
        assert!(!r.requires_airplay2());
        assert_eq!(r.transport(), Some(Transport::RaopLegacy));
    }

    #[test]
    fn homepod_routes_to_airplay2_even_with_legacy_et() {
        // HomePod advertises RAOP with et that includes 0/1, but gates on
        // pairing — must route to AP2.
        let r = renderer(
            Some("AudioAccessory5,1"),
            vec![0, 3, 5],
            Some(FEAT_AUDIO | FEAT_TRANSIENT_PAIRING | FEAT_PTP),
            7000,
            Some(7000),
        );
        assert!(r.is_homepod());
        assert!(r.requires_airplay2());
        assert!(r.supports_airplay2());
        assert_eq!(r.transport(), Some(Transport::AirPlay2));
        assert!(r.expects_ptp());
    }

    #[test]
    fn real_sonos_features_classify_as_ap2_with_ptp() {
        // The exact `features` word a Sonos advertises on _airplay._tcp:
        // AirPlay 2 with PTP and buffered audio.
        let ft = parse_features("0x445F8A00,0x1C340");
        assert!(ft.is_some(), "split-hex features should parse");
        let r = renderer(Some("One"), vec![0, 4], ft, 5000, Some(7000));
        assert!(r.supports_airplay2(), "Sonos must support AirPlay 2");
        assert!(r.expects_ptp(), "Sonos advertises PTP (feature bit 41)");
        assert!(r.supports_buffered_audio(), "Sonos advertises buffered audio (bit 40)");
        // It is still played over AirPlay 1 first, which is what iTunes
        // does (packet capture: /auth-setup opener, realtime UDP, NTP
        // timing); AirPlay 2 is the fallback the app tries next.
        assert!(r.supports_legacy_raop());
        assert!(!r.requires_airplay2());
        assert_eq!(r.transport(), Some(Transport::RaopLegacy));
    }

    #[test]
    fn appletv_with_legacy_et_prefers_legacy() {
        // Apple TV supports HK pairing but also legacy RAOP: it doesn't
        // require AirPlay 2 and is listed under AirPlay 1, and a connect
        // tries AirPlay 2 first, AirPlay 1 after it.
        let r = renderer(
            Some("AppleTV6,2"),
            vec![0, 1],
            Some(FEAT_AUDIO | FEAT_HK_PAIRING | FEAT_TRANSIENT_PAIRING),
            7000,
            Some(7000),
        );
        assert!(!r.requires_airplay2());
        assert_eq!(r.transport(), Some(Transport::RaopLegacy));
        assert!(r.airplay2_first());
    }

    /// What a receiver's model and announcements say of it, as the delay
    /// defaults read it: HomePod minis of both generations, Apple's models,
    /// and AirPlay 2 announced by the `_airplay._tcp` record or by the
    /// features word of the `_raop._tcp` record, when that word has the
    /// audio bit and a HomeKit pairing bit (an AirPlay 1-era word has
    /// neither pairing bit).
    #[test]
    fn models_and_announcements_tell_minis_apple_and_airplay_2() {
        let with_model = |m: Option<&str>| renderer(m, vec![0, 1], None, 5000, None);
        for (model, mini, apple) in [
            (Some("AudioAccessory5,1"), true, true),
            (Some("AudioAccessory11,1"), true, true),
            (Some("AudioAccessory1,1"), false, true),
            (Some("AudioAccessory6,1"), false, true),
            (Some("AppleTV6,2"), false, true),
            (Some("AirPort10,115"), false, true),
            (Some("MacBookPro18,1"), false, true),
            (Some("iMac21,1"), false, true),
            (Some("One"), false, false),
            (Some("Dock1,1"), false, false),
            (None, false, false),
        ] {
            let r = with_model(model);
            assert_eq!((r.is_homepod_mini(), r.is_apple()), (mini, apple), "{model:?}");
        }
        let raop_ft = |ft: &str| {
            let mut r = with_model(Some("One"));
            r.raop.txt = vec![("et".into(), "0,4".into()), ("ft".into(), ft.into())];
            r
        };
        assert!(raop_ft("0x445F8A00,0x1C340").announces_airplay2());
        assert!(!raop_ft("0x5A7FFFF7,0xE").announces_airplay2());
        assert!(!raop_ft("not a number").announces_airplay2());
        assert!(!with_model(Some("Dock1,1")).announces_airplay2());
        let ap2 = renderer(Some("One"), vec![0, 4], Some(FEAT_AUDIO | FEAT_TRANSIENT_PAIRING), 5000, Some(7000));
        assert!(ap2.announces_airplay2());
    }

    /// AirPlay 2 goes first for Apple TVs and HomePods that offer it, by
    /// what they announce; not for an Apple TV without it, nor for other
    /// receivers that don't require it. An Apple TV that AirPlay 2 now goes
    /// first to (it has a usable AirPlay 1 record) isn't offered the
    /// buffered stream it announces; one that went AirPlay 2 first before
    /// (no usable AirPlay 1 record) still is, as other receivers are.
    #[test]
    fn apple_devices_that_offer_airplay_2_get_it_first() {
        let ft = Some(FEAT_AUDIO | FEAT_TRANSIENT_PAIRING | FEAT_PTP | FEAT_BUFFERED_AUDIO);
        let apple_tv = renderer(Some("AppleTV14,1"), vec![0, 1], ft, 7000, Some(7000));
        let homepod = renderer(Some("AudioAccessory5,1"), vec![0, 3, 5], ft, 7000, Some(7000));
        let old_apple_tv = renderer(Some("AppleTV3,2"), vec![0, 1], Some(FEAT_AUDIO), 7000, Some(7000));
        let sonos = renderer(Some("One"), vec![0, 4], ft, 5000, Some(7000));
        assert!(apple_tv.is_apple_tv() && apple_tv.airplay2_first());
        assert!(homepod.airplay2_first());
        assert!(old_apple_tv.is_apple_tv() && !old_apple_tv.supports_airplay2() && !old_apple_tv.airplay2_first());
        assert!(!sonos.is_apple_tv() && !sonos.airplay2_first());
        assert!(apple_tv.supports_legacy_raop() && apple_tv.supports_buffered_audio() && !apple_tv.offers_buffered_stream());
        assert!(sonos.offers_buffered_stream() && homepod.offers_buffered_stream());
        // Its AirPlay 1 record not read, or not one AirPlay 1 can use.
        let unread = renderer(Some("AppleTV14,1"), vec![], ft, 0, Some(7000));
        let unusable = renderer(Some("AppleTV14,1"), vec![3, 5], ft, 7000, Some(7000));
        for apple_tv in [unread, unusable] {
            assert!(apple_tv.requires_airplay2() && apple_tv.offers_buffered_stream(), "{apple_tv:?}");
        }
    }

    /// What a receiver announces about its software is one line, each part
    /// from `_airplay._tcp` where it says, else from `_raop._tcp`; values
    /// keep version characters only and are cut short. One speaker read
    /// from its `_raop._tcp` record, from its `_airplay._tcp` record or from
    /// both gives lines with different parts, and every two of them are
    /// the same firmware; a part announced with another value is another.
    #[test]
    fn the_announced_firmware_is_one_line_from_either_record() {
        use crate::airplay::record::same_firmware;
        let lan = || LanTargets::from_networks([("192.168.1.1".parse().unwrap(), 24)]);
        let state = AirPlayDiscoveryState::with_lan(lan());
        let txt = [("et", "0,1"), ("cn", "0,1"), ("vs", "1005.13.2"), ("ov", "27.2")];
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE31@Den", "192.168.1.65", &txt));
        let from_raop = state.find_by_id("airplay:AABBCCDDEE31").unwrap();
        assert_eq!(from_raop.firmware.as_deref(), Some("os=27.2 airplay=1005.13.2"));
        let ap_txt = |fv: &'static str| {
            [("deviceid", "AA:BB:CC:DD:EE:31"), ("features", "0x445F8A00,0x1C340"), ("srcvers", "1005.13.2"), ("fv", fv)]
        };
        let ap = |fv| ServiceInfo::new(AIRPLAY_SERVICE, "Den", "den.local.", "192.168.1.65", 7000, &ap_txt(fv)[..]).unwrap();
        ingest_resolution(&state, AIRPLAY_SERVICE, &ap("p20.\u{1}T<x>"));
        let both = state.find_by_id("airplay:AABBCCDDEE31").unwrap();
        assert_eq!(both.firmware.as_deref(), Some("os=27.2 airplay=1005.13.2 fw=p20.Tx"));
        let alone = AirPlayDiscoveryState::with_lan(lan());
        ingest_resolution(&alone, AIRPLAY_SERVICE, &ap("p20.\u{1}T<x>"));
        let from_airplay = alone.find_by_id("airplay:AABBCCDDEE31").unwrap();
        assert_eq!(from_airplay.firmware.as_deref(), Some("airplay=1005.13.2 fw=p20.Tx"));
        let views = [&from_raop.firmware, &both.firmware, &from_airplay.firmware];
        for a in views {
            for b in views {
                assert!(same_firmware(a.as_deref(), b.as_deref()), "{a:?} / {b:?}");
            }
        }
        let updated = AirPlayDiscoveryState::with_lan(lan());
        ingest_resolution(&updated, AIRPLAY_SERVICE, &ap("p20.Ty"));
        let updated = updated.find_by_id("airplay:AABBCCDDEE31").unwrap().firmware;
        assert!(!same_firmware(updated.as_deref(), both.firmware.as_deref()));
        assert!(same_firmware(updated.as_deref(), from_raop.firmware.as_deref()), "a view without the part that changed can't tell");
        let long = "9".repeat(80);
        let software = software_of(|k| (k == "srcvers").then(|| long.clone()), AIRPLAY_SOFTWARE_KEYS);
        assert_eq!(announced_firmware(Some(&software), &Software::default()).unwrap().len(), "airplay=".len() + SOFTWARE_VALUE_CHARS);
        assert_eq!(announced_firmware(None, &Software::default()), None);
    }

    #[test]
    fn fairplay_only_without_ap2_is_unsupported() {
        let r = renderer(Some("Speaker1,1"), vec![3, 5], None, 5000, None);
        assert!(!r.supports_legacy_raop());
        assert!(!r.supports_airplay2());
        assert_eq!(r.transport(), None);
        assert!(!r.is_supported());
    }

    /// Follow the reference senders: no `cn` means ALAC, no `et` means
    /// plaintext; a `tp` without UDP rules the receiver out; FairPlay-only
    /// stays unsupported.
    #[test]
    fn a_receiver_without_a_codec_list_plays_alac() {
        let mut r = renderer(Some("Dock"), vec![0], None, 5000, None);
        r.codecs = vec![];
        assert!(r.supports_legacy_raop());
        assert_eq!(r.transport(), Some(Transport::RaopLegacy));
        r.encryption_types = vec![];
        assert!(r.supports_legacy_raop(), "no et: plaintext");
        assert_eq!(r.raop_encryption_types(), [0]);
        r.codecs = vec![0, 2];
        assert!(!r.supports_legacy_raop(), "a codec list without ALAC");
        r.codecs = vec![];
        r.raop.transports = Some(vec!["TCP".into()]);
        assert!(!r.supports_legacy_raop(), "TCP only");
        r.raop.transports = Some(vec!["TCP".into(), "udp".into()]);
        assert!(r.supports_legacy_raop());
        r.encryption_types = vec![3, 5];
        assert!(!r.supports_legacy_raop(), "FairPlay only");
    }

    /// `et` lists 4 without 0 or 1: an MFi receiver, played like one that
    /// lists 0 and 4.
    #[test]
    fn an_mfi_only_receiver_is_played_like_et_0_4() {
        for et in [vec![4], vec![3, 4, 5], vec![4, 5]] {
            let r = renderer(Some("Dock"), et.clone(), None, 5000, None);
            assert!(r.supports_legacy_raop(), "{et:?}");
            assert_eq!(r.transport(), Some(Transport::RaopLegacy));
            assert!(r.raop_encryption_types().contains(&0));
            assert!(!r.prefers_rsa_encryption());
        }
        // Lists that already say what to do are left as they are.
        assert_eq!(renderer(None, vec![0, 4], None, 5000, None).raop_encryption_types(), [0, 4]);
        assert_eq!(renderer(None, vec![1, 4], None, 5000, None).raop_encryption_types(), [1, 4]);
    }

    #[test]
    fn track_text_only_to_receivers_whose_md_lists_text() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE01@A", "192.168.1.5", &[("md", "0,1,2")]));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE02@B", "192.168.1.6", &[("md", "1,2")]));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE03@C", "192.168.1.7", &[("et", "0")]));
        let wants = |id: &str| state.find_by_id(id).unwrap().wants_track_text();
        assert!(wants("airplay:AABBCCDDEE01"));
        assert!(!wants("airplay:AABBCCDDEE02"));
        assert!(!wants("airplay:AABBCCDDEE03"));
        assert_eq!(state.find_by_id("airplay:AABBCCDDEE01").unwrap().raop.metadata, [0, 1, 2]);
    }

    #[test]
    fn only_a_newcomers_id_has_the_instance_form() {
        let state = conflict_state();
        assert!(is_instance_id(NEWCOMER));
        assert!(is_instance_id(&state.find_by_id(NEWCOMER).unwrap().stable_id()));
        for id in ["airplay:B8E93735AC11", "airplay:pair:3F2A/x", "airplay:manual-192.168.1.20:7000", "airplay:/x", "airplay:B8E93735AC11/", "uuid:RINCON_1/x"] {
            assert!(!is_instance_id(id), "{id}");
        }
    }

    #[test]
    fn an_empty_tp_counts_as_none() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE11@E", "192.168.1.5", &[("tp", ""), ("et", "0"), ("cn", "1")]));
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEE12@F", "192.168.1.6", &[("tp", " , "), ("et", "0"), ("cn", "1")]));
        for id in ["airplay:AABBCCDDEE11", "airplay:AABBCCDDEE12"] {
            let r = state.find_by_id(id).unwrap();
            assert_eq!(r.raop.transports, None);
            assert!(r.supports_legacy_raop());
        }
    }

    #[test]
    fn tp_is_read_from_the_txt_record() {
        let state = AirPlayDiscoveryState::with_lan(home_lan());
        ingest_resolution(&state, RAOP_SERVICE, &raop_info("AABBCCDDEEFF@T", "192.168.1.5", &[("tp", "TCP"), ("et", "0")]));
        let r = state.find_by_id("airplay:AABBCCDDEEFF").unwrap();
        assert_eq!(r.raop.transports, Some(vec!["TCP".to_string()]));
        assert!(r.codecs.is_empty());
        assert!(!r.supports_legacy_raop());
    }

    #[test]
    fn rsa_preference_targets_airport_express_not_sonos() {
        // Sonos-class (et=0,4, no ek, model is a friendly name) → plaintext.
        let sonos = renderer(Some("Picture frame"), vec![0, 4], None, 5000, None);
        assert!(!sonos.prefers_rsa_encryption(), "Sonos must stay on plaintext");

        // Classic AirPort Express gen2 (am=AirPort4,x, et=0,1) → RSA.
        let apex2 = renderer(Some("AirPort4,107"), vec![0, 1], None, 5000, None);
        assert!(apex2.prefers_rsa_encryption());

        // AP2-era AirPort Express (am=AirPort10,x, et=0,4) → plaintext.
        let apex_ap2 = renderer(Some("AirPort10,115"), vec![0, 4], None, 5000, None);
        assert!(!apex_ap2.prefers_rsa_encryption());

        // ek=1 with et=1 available → RSA (classic AirPort Express gen1).
        let mut ek = renderer(None, vec![0, 1], None, 5000, None);
        ek.encryption_key_required = true;
        assert!(ek.prefers_rsa_encryption());

        // ek=1 but no et=1 on offer → we can't RSA, so no.
        let mut ek_no_rsa = renderer(Some("Weird"), vec![0], None, 5000, None);
        ek_no_rsa.encryption_key_required = true;
        assert!(!ek_no_rsa.prefers_rsa_encryption());

        // Third-party et=0,1 plaintext speaker (no ek, non-AirPort model)
        // → plaintext (must NOT force RSA, which would break it).
        let thirdparty = renderer(Some("Denon"), vec![0, 1], None, 5000, None);
        assert!(!thirdparty.prefers_rsa_encryption());

        // et=0,1,4 with ek=1 → still plaintext (et=4 present ⇒ AP2-era,
        // takes plaintext regardless of ek — matches OwnTone APEX3).
        let mut et4_ek = renderer(Some("AirPort4,999"), vec![0, 1, 4], None, 5000, None);
        et4_ek.encryption_key_required = true;
        assert!(!et4_ek.prefers_rsa_encryption());
    }
}
