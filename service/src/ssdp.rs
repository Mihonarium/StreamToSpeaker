//! SSDP (Simple Service Discovery Protocol) discovery for Sonos / OpenHome
//! renderers.
//!
//! Sends M-SEARCH multicasts to 239.255.255.250:1900 with the relevant
//! Search Target headers, then fetches the device description XML from the
//! LOCATION URL each responder advertises. The XML parser walks the
//! `<service>` list and extracts the control / event sub-URLs we need.

use anyhow::{anyhow, Context, Result};
use log::{debug, info, warn};
use crate::discovery_net::{shown, LanTargets, Reach, Reported, ADD_BY_ADDRESS};
use socket2::{Domain, Protocol, Socket, Type};
use crate::device_http::{self, Limits, Version};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Resolved details for one renderer.
#[derive(Debug, Clone)]
pub struct Renderer {
    /// Friendly name from the device description.
    pub friendly_name: String,
    /// IP we use for control plane.
    pub ip: IpAddr,
    /// Base URL (scheme://host:port) for resolving relative control URLs.
    pub base_url: String,
    /// SetAVTransportURI / Play / Stop endpoint.
    pub av_transport_control_url: String,
    /// SetVolume / SetMute / GetVolume endpoint.
    pub rendering_control_control_url: Option<String>,
    /// Event subscription URL for RenderingControl.
    pub rendering_control_event_url: Option<String>,
    /// Event subscription URL for AVTransport (handy for transport state).
    pub av_transport_event_url: Option<String>,
    /// GetProtocolInfo endpoint: the ConnectionManager of the device that
    /// holds the AVTransport (a Sonos has another under its MediaServer).
    pub connection_manager_control_url: Option<String>,
    /// Cached UDN if available.
    pub udn: Option<String>,
    /// Sonos only: ZoneGroupTopology control URL (GetZoneGroupState).
    /// Present ⇒ the device participates in Sonos zone grouping.
    pub zone_group_topology_control_url: Option<String>,
    /// Sonos only: GroupRenderingControl control URL — group-wide volume
    /// on the coordinator (SetGroupVolume scales every member).
    pub group_rendering_control_control_url: Option<String>,
    /// Sonos only: GroupRenderingControl event URL (GroupVolume NOTIFYs).
    pub group_rendering_control_event_url: Option<String>,
    /// Sonos only: the room's name ("Living Room"), as the Sonos app shows
    /// it: the description's `roomName`, then the zone topology's name
    /// once one is read. A Sonos description's friendlyName is the
    /// device's address and model ("192.168.1.30 - Sonos One - RINCON_…").
    pub zone_name: Option<String>,
    /// Sonos only: the room is a stereo pair, two speakers that play as
    /// one (from the zone topology).
    pub stereo_pair: bool,
    /// Zone names of the OTHER visible members of the group this
    /// renderer coordinates. Empty ⇒ standalone (or non-Sonos). Filled
    /// by `sonos::apply_topology`.
    pub group_members: Vec<String>,
    /// Addresses this coordinator listed in its own topology, for naming requests.
    pub reported_members: Option<(Instant, Vec<IpAddr>)>,
    /// Addresses reported by the coordinator and independently confirmed by those members.
    pub group_member_addrs: Vec<IpAddr>,
    /// Sonos only: the ids (`uuid:RINCON_…`) of the OTHER rooms of the
    /// group this renderer coordinates, from the zone topology. A room
    /// that plays as part of a group has no row of its own.
    pub group_member_ids: Vec<String>,
    /// Devices discovery folded into this group on their own reports,
    /// each with its address and its own name. This identifies a device
    /// asking for the sound and suppresses its separate AirPlay row.
    /// Stream admission uses `group_member_addrs`.
    pub hidden_devices: Vec<(IpAddr, String)>,
    /// Member address and id corroborated by that member's discovery answer.
    pub confirmed_members: Vec<(IpAddr, String)>,
    /// Every address the LOCATION host resolves to (just `ip` when the
    /// LOCATION carries a literal address). Privacy mode admits all of
    /// them, so a hostname resolving AAAA-first can't get the speaker
    /// refused.
    pub host_addrs: Vec<IpAddr>,
    /// `modelName` from the device description.
    pub model_name: Option<String>,
    /// Several different devices claim this renderer's UDN, so it is
    /// identified by its address instead (see `stable_id`).
    pub udn_conflict: bool,
}

/// Shared discovery state.  The main loop owns one; the SSDP thread
/// updates it.
#[derive(Default)]
pub struct DiscoveryState {
    inner: Mutex<Vec<Renderer>>,
    identity: Mutex<IdentityState>,
    memory: ScanMemory,
}

/// What the scans into one discovery list remember from one to the next,
/// forgotten with the list ([`DiscoveryState::clear`]).
#[derive(Default)]
pub struct ScanMemory {
    /// What each Sonos unit last said about itself (bonded, grouped or
    /// listed), for the scans where asking it fails.
    pub(crate) self_reports: crate::sonos::SelfReports,
    /// The targets and devices whose refusal is already in the log.
    pub(crate) reported: Reported,
    /// The Sonos systems the last scan read, each with the unit its zone
    /// topology came from.
    pub(crate) topology_sources: Mutex<Vec<crate::sonos::TopologySource>>,
    /// Where a unit sends this PC its events, for reading a topology the
    /// unit won't give when asked; the app sets it.
    topology_events: Mutex<Option<crate::sonos::EventsTo>>,
}

impl ScanMemory {
    fn clear(&self) {
        self.self_reports.clear();
        self.reported.clear();
        self.topology_sources.lock().unwrap().clear();
    }

    /// From now on, a unit that won't give its topology when asked is read
    /// from the event it sends to `to`.
    pub fn send_topology_events_to(&self, to: crate::sonos::EventsTo) {
        *self.topology_events.lock().unwrap() = Some(to);
    }

    pub(crate) fn topology_events(&self) -> Option<crate::sonos::EventsTo> {
        self.topology_events.lock().unwrap().clone()
    }
}

/// Which addresses each UDN is trusted at. A UDN is self-reported, so
/// two devices can claim the same one; see [`resolve_udn_conflicts`].
#[derive(Default)]
struct IdentityState {
    /// UDN → every address it has been accepted at as one device (more
    /// than one for a multi-homed device). Grows while the same device
    /// keeps answering at more addresses, and is replaced when the device
    /// is seen only at new addresses (a DHCP move).
    pins: HashMap<String, Vec<IpAddr>>,
    /// UDNs whose control address went unanswered in the last scan while
    /// another of its pinned addresses answered; the control address is
    /// kept for one such scan before moving.
    control_missed: HashMap<String, u32>,
    /// UDN → addresses of different devices currently claiming it. The
    /// UDN itself selects nothing; each claimant is listed under its
    /// address instead.
    conflicted: HashMap<String, Vec<IpAddr>>,
}

/// Path part of a URL, for comparing the same device seen at two hosts.
fn url_path(u: &str) -> &str {
    let rest = u.split_once("://").map(|(_, r)| r).unwrap_or(u);
    rest.find('/').map(|i| &rest[i..]).unwrap_or("/")
}

/// Do two descriptions with the same UDN describe one device reachable at
/// several addresses (same name, model and control paths)?
fn same_device(a: &Renderer, b: &Renderer) -> bool {
    a.friendly_name == b.friendly_name
        && a.model_name == b.model_name
        && url_path(&a.av_transport_control_url) == url_path(&b.av_transport_control_url)
        && a.rendering_control_control_url.as_deref().map(url_path) == b.rendering_control_control_url.as_deref().map(url_path)
        && a.rendering_control_event_url.as_deref().map(url_path) == b.rendering_control_event_url.as_deref().map(url_path)
}

/// One entry for a device: `control` is the entry used to control it,
/// and every address in `addrs` is admitted for streaming.
fn with_addrs(mut control: Renderer, addrs: &[IpAddr]) -> Renderer {
    control.host_addrs.extend(addrs.iter().copied());
    control.host_addrs.push(control.ip);
    control.host_addrs.sort();
    control.host_addrs.dedup();
    control
}

/// Settle UDN collisions in one discovery pass. `prev` is the list the
/// previous pass produced.
///
/// * Claimants at pinned addresses are kept, and so is any other claimant
///   with the same description as a kept one (the device answering at one
///   more address); its address joins the pin set. Claimants that differ
///   are dropped while a pinned one is present.
/// * With no pinned claimant: a single address is accepted and becomes the
///   pin set (a DHCP move); several addresses with the same description
///   are one multi-homed device (Ethernet and Wi-Fi, or seen through
///   several adapters) and are pinned together.
/// * Claimants that remain but describe different devices — strangers
///   with no pin, or pinned addresses whose descriptions have diverged —
///   are each listed marked `udn_conflict`, selected by address, and the
///   UDN is reported as conflicted.
///
/// A device is one entry controlled through one address — the previous
/// control address while it answers, kept through one scan that misses it
/// — and admitted for streaming at every pinned address, so a lost SSDP
/// reply neither moves control nor shuts an interface out.
///
/// The cost of trusting matching descriptions: a device that copies a
/// speaker's whole description is accepted as part of it. Identity is
/// self-reported, so nothing here can prove which claimant is genuine;
/// what is refused is a different device taking over a known identity.
fn resolve_udn_conflicts(
    list: Vec<Renderer>,
    ident: &mut IdentityState,
    prev: &[Renderer],
) -> (Vec<Renderer>, HashMap<String, Vec<IpAddr>>) {
    let mut out = Vec::with_capacity(list.len());
    let mut by_udn: HashMap<String, Vec<Renderer>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for r in list {
        match r.udn.clone() {
            Some(udn) => {
                if !by_udn.contains_key(&udn) {
                    order.push(udn.clone());
                }
                let v = by_udn.entry(udn).or_default();
                // One entry per address.
                if !v.iter().any(|e| e.ip == r.ip) {
                    v.push(r);
                }
            }
            None => out.push(r),
        }
    }
    let mut conflicted = HashMap::new();
    for udn in order {
        let mut entries = by_udn.remove(&udn).unwrap_or_default();
        entries.sort_by_key(|r| r.ip);
        let pins = ident.pins.get(&udn).cloned().unwrap_or_default();

        let accepted: Vec<Renderer> = if entries.iter().any(|r| pins.contains(&r.ip)) {
            let (pinned, others): (Vec<Renderer>, Vec<Renderer>) =
                entries.into_iter().partition(|r| pins.contains(&r.ip));
            let (rejoin, strangers): (Vec<Renderer>, Vec<Renderer>) =
                others.into_iter().partition(|r| same_device(r, &pinned[0]));
            if !strangers.is_empty() {
                warn!(
                    "devices at {:?} claim the identity {} already seen at {:?}; ignoring them",
                    strangers.iter().map(|r| r.ip).collect::<Vec<_>>(),
                    udn,
                    pins
                );
            }
            pinned.into_iter().chain(rejoin).collect()
        } else {
            entries
        };
        let addrs: Vec<IpAddr> = accepted.iter().map(|r| r.ip).collect();

        if !accepted.windows(2).all(|w| same_device(&w[0], &w[1])) {
            warn!(
                "different devices at {:?} all claim the identity {}; each is listed under its address",
                addrs, udn
            );
            out.extend(accepted.into_iter().map(|mut r| {
                r.udn_conflict = true;
                r
            }));
            conflicted.insert(udn, addrs);
            continue;
        }

        let known = addrs.iter().any(|a| pins.contains(a));
        let mut pin_set = if known { pins.clone() } else { Vec::new() };
        pin_set.extend(addrs.iter().copied());
        pin_set.sort();
        pin_set.dedup();
        if addrs.len() > 1 {
            debug!("{} answers at {:?}; treating it as one multi-homed device", udn, addrs);
        }

        let prev_control = prev
            .iter()
            .find(|r| !r.udn_conflict && r.udn.as_deref() == Some(udn.as_str()));
        let missed = ident.control_missed.remove(&udn).unwrap_or(0);
        let entry = match prev_control {
            Some(p) if addrs.contains(&p.ip) => {
                let i = addrs.iter().position(|a| *a == p.ip).unwrap_or(0);
                with_addrs(accepted.into_iter().nth(i).expect("index of an accepted address"), &pin_set)
            }
            Some(p) if known && missed == 0 && pin_set.contains(&p.ip) => {
                ident.control_missed.insert(udn.clone(), 1);
                with_addrs(p.clone(), &pin_set)
            }
            _ => with_addrs(accepted.into_iter().next().expect("at least one claimant"), &pin_set),
        };
        ident.pins.insert(udn, pin_set);
        out.push(entry);
    }
    out.sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name));
    (out, conflicted)
}

impl DiscoveryState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn renderers(&self) -> Vec<Renderer> {
        self.inner.lock().unwrap().clone()
    }

    /// The memory a scan into this list uses (see [`discover_once`]).
    pub fn memory(&self) -> &ScanMemory {
        &self.memory
    }

    /// Set the renderer list, deduping by control URL.
    /// Duplicate UDNs from different hosts are settled by
    /// [`resolve_udn_conflicts`].
    pub fn replace(&self, mut new: Vec<Renderer>) {
        new.sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name));
        new.dedup_by(|a, b| a.av_transport_control_url == b.av_transport_control_url);
        let mut identity = self.identity.lock().unwrap();
        let prev = self.inner.lock().unwrap().clone();
        let (new, conflicted) = resolve_udn_conflicts(new, &mut identity, &prev);
        identity.conflicted = conflicted;
        *self.inner.lock().unwrap() = new;
    }

    /// Addresses of the different devices currently claiming the UDN `id`
    /// when none of them was seen with it before.
    pub fn identity_conflict(&self, id: &str) -> Option<Vec<IpAddr>> {
        self.identity.lock().unwrap().conflicted.get(id).cloned()
    }

    /// Look up a renderer by friendly name (substring, case-insensitive)
    /// or IP literal.
    pub fn find(&self, query: &str) -> Option<Renderer> {
        // Full Unicode lowercase: room names are whatever the speaker's app
        // accepts ("küche" finds "KÜCHE", "детская" finds "Детская").
        let q = query.to_lowercase();
        let hit = |name: &str| name.to_lowercase().contains(&q);
        let inner = self.inner.lock().unwrap();
        // IP literal match first.
        for r in inner.iter() {
            if r.ip.to_string() == query {
                return Some(r.clone());
            }
        }
        for r in inner.iter() {
            if hit(&r.friendly_name) {
                return Some(r.clone());
            }
        }
        // Group-aware match: "--player Kitchen" should find the group
        // entry that contains Kitchen even though the row is named after
        // its coordinator.
        for r in inner.iter() {
            let zone_hit = r.zone_name.as_deref().is_some_and(hit);
            let member_hit = r.group_members.iter().any(|m| hit(m));
            if zone_hit || member_hit {
                return Some(r.clone());
            }
        }
        None
    }

    /// Forget every renderer (discovery moved to another network, or
    /// paused because its adapter went away).
    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
        self.memory.clear();
    }

    /// Match by stable id (UDN if available, otherwise IP literal).
    /// Used by the `/api/select` HTTP endpoint.
    /// A UDN claimed by several different devices (see
    /// `identity_conflict`) matches nothing; those devices are selected by
    /// address. UDN matches take precedence over IP literals, so a device
    /// can't shadow another by advertising its address as a UDN.
    pub fn find_by_id(&self, id: &str) -> Option<Renderer> {
        if let Some(addrs) = self.identity_conflict(id) {
            warn!("not selecting {}: claimed by several devices ({:?})", id, addrs);
            return None;
        }
        let inner = self.inner.lock().unwrap();
        if let Some(r) = inner.iter().find(|r| !r.udn_conflict && r.udn.as_deref() == Some(id)) {
            return Some(r.clone());
        }
        inner.iter().find(|r| r.ip.to_string() == id).cloned()
    }
}

impl Renderer {
    /// Addresses advertised for this renderer itself, excluding other rooms.
    pub fn own_addresses(&self) -> impl Iterator<Item = IpAddr> + '_ {
        std::iter::once(self.ip).chain(self.host_addrs.iter().copied())
    }

    /// Every address this renderer is known to use, for the privacy
    /// gate: the control-plane IP and all addresses its LOCATION host
    /// resolves to.
    pub fn stream_peers(&self) -> Vec<IpAddr> {
        let mut v: Vec<_> = self.own_addresses().collect();
        v.extend(self.group_member_addrs.iter().copied());
        v.sort();
        v.dedup();
        v
    }

    /// A Sonos (IKEA SYMFONISK included): its description has the
    /// ZoneGroupTopology service.
    pub fn is_sonos(&self) -> bool {
        self.zone_group_topology_control_url.is_some()
    }

    /// Stable identifier suitable for `find_by_id`. UDN if the device
    /// advertises one, IP literal as fallback.
    pub fn stable_id(&self) -> String {
        match &self.udn {
            Some(udn) if !self.udn_conflict => udn.clone(),
            _ => self.ip.to_string(),
        }
    }

    /// True when this renderer coordinates a Sonos group with at least
    /// one other audible speaker.
    pub fn is_group(&self) -> bool {
        !self.group_members.is_empty()
    }

    /// This room's own name, even while it leads other rooms.
    pub(crate) fn room_name(&self) -> &str {
        self.zone_name.as_deref().filter(|n| !n.trim().is_empty()).unwrap_or(&self.friendly_name)
    }

    /// Name to show the user: a Sonos zone by its room ("Kitchen", also a
    /// stereo pair or a home-theatre set), a Sonos group by every room
    /// that plays ("Living Room + Kitchen + Patio"), any other speaker by
    /// its device friendlyName.
    pub fn display_name(&self) -> String {
        let name = std::iter::once(self.room_name())
            .chain(self.group_members.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" + ");
        if self.udn_conflict {
            // Another device claims the same identity: tell them apart.
            format!("{} ({})", name, self.ip)
        } else {
            name
        }
    }

    /// Is `other` the same device as this one: the same UDN reachable at
    /// a shared address (or, without a UDN, the same address)? Robust to
    /// `stable_id` switching between UDN and address as identity
    /// conflicts appear and clear.
    pub fn same_device_as(&self, other: &Renderer) -> bool {
        let addrs = |r: &Renderer| {
            let mut v = r.host_addrs.clone();
            v.push(r.ip);
            v
        };
        let mine = addrs(self);
        let shares_addr = addrs(other).iter().any(|a| mine.contains(a));
        match (&self.udn, &other.udn) {
            (Some(a), Some(b)) => a == b && shares_addr,
            (None, None) => self.ip == other.ip,
            _ => false,
        }
    }

    /// GroupRenderingControl control URL, but only when volume should
    /// actually be group-routed (a real multi-speaker group). Standalone
    /// Sonos zones use plain RenderingControl — identical behavior to
    /// pre-group builds.
    pub fn group_volume_control_url(&self) -> Option<&str> {
        if self.is_group() {
            self.group_rendering_control_control_url.as_deref()
        } else {
            None
        }
    }

    /// The event URL our GENA volume-sync subscription should use:
    /// GroupRenderingControl for a group (GroupVolume events reflect the
    /// group slider), plain RenderingControl otherwise.
    pub fn volume_event_url(&self) -> Option<&str> {
        if self.group_volume_control_url().is_some() {
            self.group_rendering_control_event_url.as_deref()
        } else {
            self.rendering_control_event_url.as_deref()
        }
    }
}

#[cfg(test)]
impl Renderer {
    /// A Sonos room at `ip`, every service on that address, for tests
    /// elsewhere in the crate.
    pub(crate) fn sonos_for_tests(udn: &str, room: &str, ip: &str) -> Renderer {
        let ip: IpAddr = ip.parse().unwrap();
        let base = format!("http://{ip}:1400");
        Renderer {
            friendly_name: format!("{ip} - Sonos One - {}", udn.trim_start_matches("uuid:")),
            ip,
            av_transport_control_url: format!("{base}/MediaRenderer/AVTransport/Control"),
            rendering_control_control_url: Some(format!("{base}/MediaRenderer/RenderingControl/Control")),
            rendering_control_event_url: Some(format!("{base}/MediaRenderer/RenderingControl/Event")),
            av_transport_event_url: Some(format!("{base}/MediaRenderer/AVTransport/Event")),
            connection_manager_control_url: None,
            udn: Some(udn.into()),
            zone_group_topology_control_url: Some(format!("{base}/ZoneGroupTopology/Control")),
            group_rendering_control_control_url: Some(format!("{base}/MediaRenderer/GroupRenderingControl/Control")),
            group_rendering_control_event_url: Some(format!("{base}/MediaRenderer/GroupRenderingControl/Event")),
            zone_name: Some(room.into()),
            stereo_pair: false,
            group_members: Vec::new(),
            group_member_addrs: Vec::new(),
            group_member_ids: Vec::new(),
            confirmed_members: Vec::new(),
            reported_members: None,
            hidden_devices: Vec::new(),
            host_addrs: vec![ip],
            model_name: Some("Sonos One".into()),
            udn_conflict: false,
            base_url: base,
        }
    }
}

/// Search Targets we hunt for. Sonos answers to both.
const SEARCH_TARGETS: &[&str] = &[
    "urn:schemas-upnp-org:device:MediaRenderer:1",
    "urn:av-openhome-org:service:Product:1",
];

const SSDP_MULTICAST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);

/// Where an SSDP search goes out from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchScope {
    /// Every non-loopback IPv4 interface.
    All,
    /// One local IPv4 only (a pinned address or the chosen adapter's).
    Iface(Ipv4Addr),
    /// Don't search: the chosen adapter is unavailable, and searching
    /// elsewhere instead would defeat the choice.
    Paused,
}

impl SearchScope {
    /// The `iface` argument of [`discover_once`], or None when paused.
    pub fn iface(self) -> Option<Option<Ipv4Addr>> {
        match self {
            SearchScope::All => Some(None),
            SearchScope::Iface(ip) => Some(Some(ip)),
            SearchScope::Paused => None,
        }
    }
}

/// Shared "where to search" query, re-read before every sweep.
pub type ScopeFn = Arc<dyn Fn() -> SearchScope + Send + Sync>;

/// Spawn the SSDP discovery background thread.  Runs an initial discovery
/// immediately and then every `interval` afterwards, each sweep from
/// wherever `scope` says at that moment (see [`discover_once`]). A sweep
/// whose scope changed while it ran is discarded — its results belong to
/// the old network. `after` runs once a sweep's list is in place.
pub fn spawn_discovery(state: Arc<DiscoveryState>, interval: Duration, scope: ScopeFn, after: Box<dyn Fn() + Send>) {
    spawn_discovery_on(thread::Builder::new(), state, interval, scope, after);
}

/// If the search thread can't start, the window can still search again.
fn spawn_discovery_on(
    builder: thread::Builder,
    state: Arc<DiscoveryState>,
    interval: Duration,
    scope: ScopeFn,
    after: Box<dyn Fn() + Send>,
) {
    let spawned = builder
        .name("stream-to-speaker-ssdp".to_string())
        .spawn(move || loop {
            let used = scope();
            match used.iface() {
                None => debug!("SSDP discovery paused (chosen adapter unavailable)"),
                Some(iface) => match discover_once(Duration::from_secs(3), iface, state.memory()) {
                    Ok(found) if scope() == used => {
                        info!("SSDP discovery: {} renderer(s) found", found.len());
                        state.replace(found);
                        after();
                    }
                    Ok(_) => debug!("SSDP sweep discarded: discovery scope changed meanwhile"),
                    Err(e) => warn!("SSDP discovery failed: {}", e),
                },
            }
            thread::sleep(interval);
        });
    if let Err(e) = spawned {
        warn!("SSDP discovery couldn't start ({}); speakers are found when the window searches again", e);
    }
}

/// One-shot discovery. Returns a deduped list of renderers.
/// `iface` pins the search to one local IPv4 (from `--advertise-ip` /
/// `--bind`); `None` searches from every non-loopback IPv4 interface,
/// so a speaker on a second NIC is found even when a VPN owns the
/// default route. `memory` is the memory of the list the result goes
/// into ([`DiscoveryState::memory`]).
pub fn discover_once(timeout: Duration, iface: Option<Ipv4Addr>, memory: &ScanMemory) -> Result<Vec<Renderer>> {
    // A pinned interface stays strict: failing to search from it is an
    // error, not a silent fallback to whatever the OS picks.
    if let Some(ip) = iface {
        return collect_renderers(vec![search_socket(ip)?], timeout, memory);
    }
    let ifaces = local_ipv4_interfaces();
    let mut sockets: Vec<UdpSocket> = Vec::new();
    for ip in &ifaces {
        match search_socket(*ip) {
            Ok(s) => sockets.push(s),
            Err(e) => debug!("SSDP search on {} failed: {:#}", ip, e),
        }
    }
    if sockets.is_empty() {
        // No usable interface list (or every bind failed): let the OS pick.
        sockets.push(search_socket(Ipv4Addr::UNSPECIFIED)?);
    }
    collect_renderers(sockets, timeout, memory)
}

/// Read M-SEARCH replies on `sockets` until `timeout`, then fetch and
/// parse each advertised device.
fn collect_renderers(sockets: Vec<UdpSocket>, timeout: Duration, memory: &ScanMemory) -> Result<Vec<Renderer>> {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    // Each LOCATION, with the address of the first reply that gave it.
    let mut locations: Vec<(String, IpAddr)> = Vec::new();

    while Instant::now() < deadline {
        for udp in &sockets {
            match udp.recv_from(&mut buf) {
                Ok((n, peer)) => {
                    let text = String::from_utf8_lossy(&buf[..n]);
                    if let Some(loc) = extract_header(&text, "LOCATION") {
                        if !locations.iter().any(|(l, _)| *l == loc) {
                            debug!("SSDP response LOCATION={} from {}", loc, peer.ip());
                            locations.push((loc, peer.ip()));
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => debug!("SSDP recv error: {}", e),
            }
        }
    }

    let lan = LanTargets::current();
    let reach = Reach { lan: &lan, reported: &memory.reported };
    let mut renderers = Vec::new();
    for loc in fetchable_locations(&locations, reach) {
        match fetch_and_parse_device(loc, Duration::from_secs(3), ServiceUrls::OnItsHost(Some(&memory.reported))) {
            Ok(r) => renderers.push(r),
            Err(e) => debug!("device fetch {} failed: {}", loc, e),
        }
    }

    // Sonos: fold zone-group topology in — hides bonded/grouped members,
    // annotates group coordinators. No-op without Sonos devices.
    crate::sonos::annotate_with_topology(&mut renderers, reach, memory);

    Ok(renderers)
}

/// The LOCATIONs discovery may fetch: those naming a device address on
/// this PC's networks (see [`LanTargets`]). Any device can answer a
/// search, so a reply could otherwise point the description fetch at
/// this PC's own services or at hosts elsewhere. Each refused target is
/// logged once (see [`Reach::allows`]).
fn fetchable_locations<'a>(locations: &'a [(String, IpAddr)], reach: Reach<'_>) -> Vec<&'a str> {
    locations
        .iter()
        .filter(|(loc, sender)| reach.allows(loc, || format!("from an SSDP reply by {}", sender)))
        .map(|(loc, _)| loc.as_str())
        .collect()
}

/// Non-loopback, non-link-local IPv4 addresses of this machine (from
/// every adapter; one without a link just fails its send and is skipped).
pub fn local_ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut v: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .map(|list| {
            list.into_iter()
                .filter_map(|i| match i.ip() {
                    IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() => {
                        Some(ip)
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v.dedup();
    v
}

/// A UDP socket bound to `ip` that has sent our M-SEARCHes out of that
/// interface. Binding to the address (not just choosing the multicast
/// interface) makes Windows send *and* receive the unicast replies on
/// that interface.
fn search_socket(ip: Ipv4Addr) -> Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    sock.set_read_timeout(Some(Duration::from_millis(50)))?;
    sock.bind(&SocketAddr::new(IpAddr::V4(ip), 0).into())?;
    sock.set_multicast_ttl_v4(2)?;
    if !ip.is_unspecified() {
        sock.set_multicast_if_v4(&ip)?;
    }
    debug!("SSDP searching from {}", ip);
    let udp: UdpSocket = sock.into();
    for st in SEARCH_TARGETS {
        let req = format!(
            "M-SEARCH * HTTP/1.1\r\n\
             HOST: 239.255.255.250:1900\r\n\
             MAN: \"ssdp:discover\"\r\n\
             MX: 2\r\n\
             ST: {}\r\n\
             USER-AGENT: stream-to-speaker/0.1\r\n\
             \r\n",
            st
        );
        udp.send_to(req.as_bytes(), SSDP_MULTICAST)
            .with_context(|| format!("sending SSDP M-SEARCH from {}", ip))?;
    }
    Ok(udp)
}

fn extract_header(response: &str, header: &str) -> Option<String> {
    let key = format!("{}:", header.to_ascii_uppercase());
    for line in response.lines() {
        let upper: String = line
            .chars()
            .take(key.len())
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if upper == key {
            let rest = &line[key.len()..];
            return Some(rest.trim().to_string());
        }
    }
    None
}

/// How far the service URLs in a device description are followed.
#[derive(Clone, Copy)]
pub(crate) enum ServiceUrls<'a> {
    /// The device was found by discovery or named in another device's
    /// topology, so its description came from the network: a service URL
    /// naming another host is ignored. That ties a discovered device's
    /// control, event and topology URLs to its own address. The ignored
    /// URLs are logged, once per device when a discovery list's memory is
    /// given.
    OnItsHost(Option<&'a Reported>),
    /// The user added the device by address. Requests to it are the
    /// user's choice, and its description may name it by a host name or
    /// another of its addresses, so its URLs are used as given.
    AsGiven,
}

pub(crate) fn fetch_and_parse_device(location: &str, timeout: Duration, urls: ServiceUrls<'_>) -> Result<Renderer> {
    let xml = http_get(location, timeout).with_context(|| format!("GET {}", location))?;
    let url = url::Url::parse(location).with_context(|| format!("parse location {}", location))?;
    let (ip, host_addrs): (IpAddr, Vec<IpAddr>) = match url.host_str() {
        Some(h) => match h.parse::<IpAddr>() {
            Ok(ip) => (ip, vec![ip]),
            Err(_) => {
                use std::net::ToSocketAddrs;
                let port = url.port().unwrap_or(80);
                // Keep every address, not just the first: the speaker may
                // fetch the stream from any of them.
                let addrs: Vec<IpAddr> = (h, port)
                    .to_socket_addrs()
                    .ok()
                    .map(|it| it.map(|sa| sa.ip()).collect())
                    .unwrap_or_default();
                let first = *addrs
                    .first()
                    .ok_or_else(|| anyhow!("could not resolve host {:?}", h))?;
                (first, addrs)
            }
        },
        None => return Err(anyhow!("no host in location {}", location)),
    };

    let mut renderer = parse_device_description(&xml, location, ip, urls)?;
    renderer.host_addrs = host_addrs;
    Ok(renderer)
}

fn parse_device_description(xml: &str, base_url: &str, ip: IpAddr, urls: ServiceUrls<'_>) -> Result<Renderer> {
    let doc = roxmltree::Document::parse(xml.trim_start()).map_err(|e| {
        // Show the first chunk of XML so we can see what failed.
        let head: String = xml.chars().take(120).collect();
        anyhow!("parsing device XML: {} — first 120 chars: {:?}", e, head)
    })?;

    let root = doc.root_element();
    let description = url::Url::parse(base_url)?;
    let base = root.children().find(|n| n.tag_name().name() == "URLBase")
        .and_then(|n| n.text()).and_then(|raw| description.join(raw.trim()).ok())
        .unwrap_or_else(|| description.clone());
    let device = root
        .descendants()
        .find(|n| n.tag_name().name() == "device")
        .ok_or_else(|| anyhow!("no <device> element"))?;

    let friendly_name = device
        .descendants()
        .find(|n| n.tag_name().name() == "friendlyName")
        .and_then(|n| n.text())
        .unwrap_or("Unknown")
        .to_string();

    let model_name = device
        .descendants()
        .find(|n| n.tag_name().name() == "modelName")
        .and_then(|n| n.text())
        .map(|s| s.trim().to_string());

    // A Sonos names its room on the root device (used below only when the
    // device has Sonos zone grouping).
    let room_name = device
        .children()
        .find(|n| n.tag_name().name() == "roomName")
        .and_then(|n| n.text())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let udn = device
        .descendants()
        .find(|n| n.tag_name().name() == "UDN")
        .and_then(|n| n.text())
        .map(|s| s.to_string());

    // Walk services. Sonos lists AVTransport and RenderingControl as
    // siblings under <serviceList>; on some renderers the MediaRenderer
    // device is nested inside the root device.
    let mut av_ctrl: Option<String> = None;
    let mut av_event: Option<String> = None;
    let mut rc_ctrl: Option<String> = None;
    let mut rc_event: Option<String> = None;
    let mut zgt_ctrl: Option<String> = None;
    let mut grc_ctrl: Option<String> = None;
    let mut grc_event: Option<String> = None;
    // The <device> holding the AVTransport used.
    let mut av_device = None;

    for svc in device.descendants().filter(|n| n.tag_name().name() == "service") {
        let st = svc
            .children()
            .find(|n| n.tag_name().name() == "serviceType")
            .and_then(|n| n.text())
            .unwrap_or("");
        let control = svc
            .children()
            .find(|n| n.tag_name().name() == "controlURL")
            .and_then(|n| n.text());
        let event = svc
            .children()
            .find(|n| n.tag_name().name() == "eventSubURL")
            .and_then(|n| n.text());
        if st.contains(":AVTransport:") {
            av_ctrl = control.map(|s| s.to_string());
            av_event = event.map(|s| s.to_string());
            av_device = svc.ancestors().find(|n| n.tag_name().name() == "device");
        } else if st.contains(":RenderingControl:") {
            rc_ctrl = control.map(|s| s.to_string());
            rc_event = event.map(|s| s.to_string());
        } else if st.contains(":ZoneGroupTopology:") {
            // Sonos zone grouping (root device on Sonos hardware).
            zgt_ctrl = control.map(|s| s.to_string());
        } else if st.contains(":GroupRenderingControl:") {
            // Sonos group-wide volume (MediaRenderer sub-device).
            grc_ctrl = control.map(|s| s.to_string());
            grc_event = event.map(|s| s.to_string());
        }
    }

    // Its ConnectionManager is the one in the same <device>.
    let cm_ctrl = av_device.and_then(|d| {
        d.children()
            .filter(|n| n.tag_name().name() == "serviceList")
            .flat_map(|list| list.children().filter(|n| n.tag_name().name() == "service"))
            .find(|svc| {
                svc.children()
                    .find(|n| n.tag_name().name() == "serviceType")
                    .and_then(|n| n.text())
                    .is_some_and(|t| t.contains(":ConnectionManager:"))
            })
            .and_then(|svc| svc.children().find(|n| n.tag_name().name() == "controlURL"))
            .and_then(|n| n.text())
            .map(str::to_string)
    });

    // Every request we later make to this device (SOAP control, GENA
    // subscriptions, Sonos topology) goes to these URLs, so for a device
    // that came from the network they must stay on the device: an
    // absolute URL naming another host is ignored (see `ServiceUrls`).
    let mut elsewhere: Vec<String> = Vec::new();
    let mut resolve = |what: &str, raw: Option<String>| -> Option<String> {
        let raw = raw?;
        let url = service_url(&description, &base, &raw, urls);
        if url.is_none() {
            elsewhere.push(format!("{} {}", what, shown(&raw)));
        }
        url
    };
    let av_ctrl = resolve("AVTransport control", av_ctrl);
    let av_event = resolve("AVTransport events", av_event);
    let rc_ctrl = resolve("RenderingControl control", rc_ctrl);
    let rc_event = resolve("RenderingControl events", rc_event);
    let zgt_ctrl = resolve("ZoneGroupTopology control", zgt_ctrl);
    let grc_ctrl = resolve("GroupRenderingControl control", grc_ctrl);
    let grc_event = resolve("GroupRenderingControl events", grc_event);
    // Its ConnectionManager only helps choose a stream profile; the
    // renderer plays without it, so one on another host is dropped
    // without advice.
    let cm_ctrl = cm_ctrl.and_then(|raw| {
        let url = service_url(&description, &base, &raw, urls);
        if url.is_none() {
            debug!("{}: ConnectionManager {} is on another host; not used", shown(&friendly_name), shown(&raw));
        }
        url
    });
    if !elsewhere.is_empty() {
        let line = || {
            format!(
                "Device {} at {} gives service URLs on another host, which are ignored: {}. \
                 If it is a speaker you want to use, {}.",
                shown(&friendly_name),
                base_url,
                elsewhere.join(", "),
                ADD_BY_ADDRESS
            )
        };
        match urls {
            ServiceUrls::OnItsHost(Some(reported)) => {
                reported.once(&format!("{} {}", base_url, udn.as_deref().unwrap_or("")), line);
            }
            _ => info!("{}", line()),
        }
    }

    let av_ctrl = av_ctrl.ok_or_else(|| anyhow!("no usable AVTransport controlURL in {:?}", friendly_name))?;
    let room_name = room_name.filter(|_| zgt_ctrl.is_some());

    Ok(Renderer {
        friendly_name,
        ip,
        base_url: description.origin().ascii_serialization(),
        av_transport_control_url: av_ctrl,
        rendering_control_control_url: rc_ctrl,
        rendering_control_event_url: rc_event,
        av_transport_event_url: av_event,
        connection_manager_control_url: cm_ctrl,
        udn,
        zone_group_topology_control_url: zgt_ctrl,
        group_rendering_control_control_url: grc_ctrl,
        group_rendering_control_event_url: grc_event,
        zone_name: room_name,
        stereo_pair: false,
        group_members: Vec::new(),
        group_member_addrs: Vec::new(),
        group_member_ids: Vec::new(),
        confirmed_members: Vec::new(),
        reported_members: None,
        hidden_devices: Vec::new(),
        host_addrs: vec![ip],
        model_name,
        udn_conflict: false,
    })
}

/// Resolve every service reference before checking it against the host that served the description.
fn service_url(description: &url::Url, base: &url::Url, raw: &str, urls: ServiceUrls<'_>) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() { return None; }
    let url = base.join(raw).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.has_host()
        && (matches!(urls, ServiceUrls::AsGiven) || url.host() == description.host()))
        .then(|| url.into())
}

/// Largest response [`http_get`] accepts. Device descriptions are a few
/// KB; anything near this is not one (a stream URL, say).
const MAX_HTTP_GET_BYTES: usize = 256 * 1024;

/// Fetch a device description: `timeout` to connect, twice that for the
/// whole answer, which must be `200`.
pub fn http_get(url_str: &str, timeout: Duration) -> Result<String> {
    // HTTP/1.0, as devices have always been asked here.
    let request = device_http::Request {
        method: "GET",
        url: url_str,
        version: Version::Http10,
        headers: &[
            ("User-Agent", device_http::USER_AGENT),
            ("Connection", "close"),
            ("Accept", "text/xml, application/xml, */*"),
        ],
        body: b"",
    };
    let limits = Limits { connect: timeout, deadline: timeout * 2, max_bytes: MAX_HTTP_GET_BYTES };
    let resp = device_http::exchange(&request, &limits)?;
    if resp.status != 200 {
        return Err(anyhow!("the device answered {}", resp.status_text()));
    }
    crate::engine::cancel::speaker_answered();
    // Strip a UTF-8 BOM if the device sends one; roxmltree rejects BOMs.
    let body = resp.body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&resp.body);

    debug!("http_get {} → {} body bytes", url_str, body.len());
    if body.len() < 200 {
        debug!("  body: {:?}", String::from_utf8_lossy(body));
    }

    Ok(String::from_utf8_lossy(body).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_thread_that_cant_start_leaves_the_app_going() {
        // A stack of 128 TiB can't be reserved: Windows and Linux refuse
        // the thread, as when either runs short of memory or threads.
        assert!(thread::Builder::new().stack_size(1 << 47).spawn(|| ()).is_err(), "this host makes such a thread");
        let builder = thread::Builder::new().stack_size(1 << 47);
        spawn_discovery_on(builder, DiscoveryState::new(), Duration::from_secs(60), Arc::new(|| SearchScope::Paused), Box::new(|| ()));
    }

    fn r(name: &str, udn: &str, ip: &str) -> Renderer {
        let ip: IpAddr = ip.parse().unwrap();
        let base = format!("http://{}:1400", ip);
        Renderer {
            friendly_name: name.into(),
            ip,
            av_transport_control_url: format!("{}/AVTransport/Control", base),
            rendering_control_control_url: Some(format!("{}/RenderingControl/Control", base)),
            rendering_control_event_url: Some(format!("{}/RenderingControl/Event", base)),
            base_url: base,
            av_transport_event_url: None,
            connection_manager_control_url: None,
            udn: Some(udn.into()),
            zone_group_topology_control_url: None,
            group_rendering_control_control_url: None,
            group_rendering_control_event_url: None,
            zone_name: None,
            stereo_pair: false,
            group_members: Vec::new(),
            group_member_addrs: Vec::new(),
            group_member_ids: Vec::new(),
            confirmed_members: Vec::new(),
            reported_members: None,
            hidden_devices: Vec::new(),
            host_addrs: vec![ip],
            model_name: Some("Model".into()),
            udn_conflict: false,
        }
    }

    #[test]
    fn duplicate_udn_keeps_the_pinned_address() {
        let state = DiscoveryState::new();
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.10")]);
        // An impostor that sorts first claims the same UDN.
        state.replace(vec![
            r("Living Room", "uuid:A", "192.168.1.10"),
            r("AAA", "uuid:A", "192.168.1.66"),
        ]);
        assert_eq!(state.renderers().len(), 1);
        let got = state.find_by_id("uuid:A").unwrap();
        assert_eq!(got.ip.to_string(), "192.168.1.10");
        assert!(state.identity_conflict("uuid:A").is_none());
    }

    #[test]
    fn duplicate_udn_without_history_is_not_selectable() {
        let state = DiscoveryState::new();
        state.replace(vec![
            r("Living Room", "uuid:A", "192.168.1.10"),
            r("AAA", "uuid:A", "192.168.1.66"),
            r("Kitchen", "uuid:B", "192.168.1.11"),
        ]);
        assert!(state.find_by_id("uuid:A").is_none());
        assert_eq!(state.identity_conflict("uuid:A").map(|v| v.len()), Some(2));
        assert!(state.find_by_id("uuid:B").is_some());
        // Once only one claimant answers, it is accepted.
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.10")]);
        assert!(state.find_by_id("uuid:A").is_some());
    }

    #[test]
    fn multi_homed_device_is_merged_and_pinned() {
        let state = DiscoveryState::new();
        state.replace(vec![
            r("Living Room", "uuid:A", "192.168.1.10"),
            r("Living Room", "uuid:A", "10.0.0.10"),
        ]);
        let list = state.renderers();
        assert_eq!(list.len(), 1);
        assert!(state.identity_conflict("uuid:A").is_none());
        let got = state.find_by_id("uuid:A").unwrap();
        assert_eq!(got.ip.to_string(), "10.0.0.10");
        let peers = got.stream_peers();
        assert!(peers.contains(&"192.168.1.10".parse().unwrap()));
        assert!(peers.contains(&"10.0.0.10".parse().unwrap()));
        // Later, a different device claiming the UDN at a new address is
        // ignored.
        let mut other = r("Living Room", "uuid:A", "192.168.1.66");
        other.model_name = Some("Other".into());
        state.replace(vec![
            r("Living Room", "uuid:A", "192.168.1.10"),
            r("Living Room", "uuid:A", "10.0.0.10"),
            other,
        ]);
        let got = state.find_by_id("uuid:A").unwrap();
        assert!(!got.stream_peers().contains(&"192.168.1.66".parse().unwrap()));
        assert_eq!(state.renderers().len(), 1);
    }

    #[test]
    fn partial_scan_keeps_control_address_and_all_pinned_peers() {
        let state = DiscoveryState::new();
        let both = || vec![r("Living Room", "uuid:A", "192.168.1.10"), r("Living Room", "uuid:A", "10.0.0.10")];
        state.replace(both());
        assert_eq!(state.find_by_id("uuid:A").unwrap().ip.to_string(), "10.0.0.10");
        // One lost reply: control stays put, both addresses stay admitted.
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.10")]);
        let got = state.find_by_id("uuid:A").unwrap();
        assert_eq!(got.ip.to_string(), "10.0.0.10");
        assert!(got.stream_peers().contains(&"192.168.1.10".parse().unwrap()));
        // Both answer again: nothing was dropped as an impostor.
        state.replace(both());
        assert_eq!(state.renderers().len(), 1);
        assert_eq!(state.find_by_id("uuid:A").unwrap().ip.to_string(), "10.0.0.10");
        // Control moves only after a second scan without it.
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.10")]);
        assert_eq!(state.find_by_id("uuid:A").unwrap().ip.to_string(), "10.0.0.10");
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.10")]);
        let got = state.find_by_id("uuid:A").unwrap();
        assert_eq!(got.ip.to_string(), "192.168.1.10");
        assert!(got.stream_peers().contains(&"10.0.0.10".parse().unwrap()));
        // And stays there when the other address returns.
        state.replace(both());
        assert_eq!(state.find_by_id("uuid:A").unwrap().ip.to_string(), "192.168.1.10");
    }

    #[test]
    fn pinned_addresses_that_diverge_are_flagged() {
        let state = DiscoveryState::new();
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.10"), r("Living Room", "uuid:A", "10.0.0.10")]);
        let mut changed = r("Living Room", "uuid:A", "10.0.0.10");
        changed.model_name = Some("Other".into());
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.10"), changed]);
        let list = state.renderers();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|x| x.udn_conflict));
        assert!(state.find_by_id("uuid:A").is_none());
        assert!(state.identity_conflict("uuid:A").is_some());
    }

    #[test]
    fn same_device_survives_an_id_switch() {
        let a = r("Living Room", "uuid:A", "192.168.1.10");
        let mut flagged = a.clone();
        flagged.udn_conflict = true;
        assert_ne!(a.stable_id(), flagged.stable_id());
        assert!(a.same_device_as(&flagged));
        assert!(!a.same_device_as(&r("Living Room", "uuid:A", "192.168.1.66")));
        assert!(!a.same_device_as(&r("Living Room", "uuid:B", "192.168.1.10")));
    }

    #[test]
    fn player_lookup_matches_non_ascii_names_in_any_case() {
        let state = DiscoveryState::new();
        let mut g = r("192.168.1.10 - Sonos One", "uuid:A", "192.168.1.10");
        g.zone_name = Some("Salón".into());
        g.group_members = vec!["Küche".into(), "Детская".into()];
        state.replace(vec![g, r("Bad Ems", "uuid:B", "192.168.1.11")]);
        for q in ["Küche", "küche", "KÜCHE", "salón", "SALÓN", "детская", "ДЕТСКАЯ"] {
            assert_eq!(state.find(q).map(|x| x.display_name()).as_deref(), Some("Salón + Küche + Детская"), "{q}");
        }
        assert_eq!(state.find("BAD").map(|x| x.friendly_name).as_deref(), Some("Bad Ems"));
        assert!(state.find("Köln").is_none());
    }

    /// A Sonos is listed by its room, as the Sonos app shows it: its
    /// description's friendlyName is its address, model and identity.
    #[test]
    fn a_sonos_is_named_by_its_room() {
        let xml = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><device>
<friendlyName>192.168.1.30 - Sonos Play:1 - RINCON_B8E9372C898401400</friendlyName><modelName>Sonos Play:1</modelName>
<UDN>uuid:RINCON_B8E9372C898401400</UDN><roomName>Kitchen</roomName><displayName>Play:1</displayName>
<serviceList>
<service><serviceType>urn:schemas-upnp-org:service:ZoneGroupTopology:1</serviceType><controlURL>/ZoneGroupTopology/Control</controlURL><eventSubURL>/ZoneGroupTopology/Event</eventSubURL></service>
</serviceList>
<deviceList><device><friendlyName>Kitchen - Sonos Play:1 Media Renderer - RINCON_B8E9372C898401400</friendlyName><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/MediaRenderer/AVTransport/Control</controlURL><eventSubURL>/MediaRenderer/AVTransport/Event</eventSubURL></service>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/MediaRenderer/RenderingControl/Control</controlURL><eventSubURL>/MediaRenderer/RenderingControl/Event</eventSubURL></service>
</serviceList></device></deviceList>
</device></root>"#;
        let ip: IpAddr = "192.168.1.30".parse().unwrap();
        let base = "http://192.168.1.30:1400";
        let sonos = parse_device_description(xml, base, ip, ServiceUrls::OnItsHost(None)).unwrap();
        assert_eq!(sonos.display_name(), "Kitchen");
        // A stereo pair or a home-theatre set is one zone, named the same.
        let mut zone = sonos.clone();
        zone.zone_name = Some("Living Room".into());
        assert_eq!(zone.display_name(), "Living Room");
        // A device without Sonos grouping keeps its friendlyName.
        let other = xml.replace("service:ZoneGroupTopology:1", "service:Other:1");
        let other = parse_device_description(&other, base, ip, ServiceUrls::OnItsHost(None)).unwrap();
        assert_eq!(other.display_name(), "192.168.1.30 - Sonos Play:1 - RINCON_B8E9372C898401400");
    }

    #[test]
    fn conflicted_group_keeps_its_label() {
        let mut g = r("Living Room", "uuid:A", "192.168.1.10");
        g.zone_name = Some("Living Room".into());
        g.group_members = vec!["Kitchen".into()];
        g.udn_conflict = true;
        assert_eq!(g.display_name(), "Living Room + Kitchen (192.168.1.10)");
    }

    #[test]
    fn conflicting_devices_are_selectable_by_address() {
        let state = DiscoveryState::new();
        let mut other = r("Living Room", "uuid:A", "192.168.1.66");
        other.model_name = Some("Other".into());
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.10"), other]);
        let list = state.renderers();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|x| x.udn_conflict));
        let ids: Vec<String> = list.iter().map(|x| x.stable_id()).collect();
        assert!(ids.contains(&"192.168.1.10".to_string()));
        assert!(ids.contains(&"192.168.1.66".to_string()));
        assert!(list.iter().any(|x| x.display_name() == "Living Room (192.168.1.66)"));
        assert!(state.find_by_id("uuid:A").is_none());
        assert_eq!(state.find_by_id("192.168.1.66").unwrap().model_name.as_deref(), Some("Other"));
    }

    #[test]
    fn udn_follows_an_address_change() {
        let state = DiscoveryState::new();
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.10")]);
        state.replace(vec![r("Living Room", "uuid:A", "192.168.1.20")]);
        assert_eq!(state.find_by_id("uuid:A").unwrap().ip.to_string(), "192.168.1.20");
        // The new address is now the pinned one.
        state.replace(vec![
            r("Living Room", "uuid:A", "192.168.1.20"),
            r("AAA", "uuid:A", "192.168.1.10"),
        ]);
        assert_eq!(state.find_by_id("uuid:A").unwrap().ip.to_string(), "192.168.1.20");
    }

    #[test]
    fn udn_match_beats_ip_literal_udn() {
        let state = DiscoveryState::new();
        state.replace(vec![
            r("AAA", "192.168.1.10", "192.168.1.66"),
            r("Living Room", "uuid:A", "192.168.1.10"),
        ]);
        assert_eq!(state.find_by_id("192.168.1.10").unwrap().ip.to_string(), "192.168.1.66");
        assert_eq!(state.find_by_id("uuid:A").unwrap().ip.to_string(), "192.168.1.10");
    }

    /// Replies from 192.168.1.30 giving `locations`.
    fn replies(locations: &[&str]) -> Vec<(String, IpAddr)> {
        let sender: IpAddr = "192.168.1.30".parse().unwrap();
        locations.iter().map(|s| (s.to_string(), sender)).collect()
    }

    #[test]
    fn only_locations_on_our_networks_are_fetched() {
        let lan = LanTargets::from_networks([(Ipv4Addr::new(192, 168, 1, 5), 24)]);
        let reported = Reported::default();
        let locations = replies(&[
            "http://192.168.1.10:1400/xml/device_description.xml",
            "http://127.0.0.1:8080/admin",
            // This PC itself: whatever listens on every interface answers here.
            "http://192.168.1.5:5901/stream.raw",
            "http://localhost:1400/xml/device_description.xml",
            "http://10.0.0.1/",
            "http://192.168.1.255/x",
            "http://192.168.1.20:49152/description.xml",
        ]);
        assert_eq!(
            fetchable_locations(&locations, Reach { lan: &lan, reported: &reported }),
            ["http://192.168.1.10:1400/xml/device_description.xml", "http://192.168.1.20:49152/description.xml"]
        );
    }

    #[test]
    fn each_refused_location_is_reported_once_until_the_list_is_cleared() {
        let lan = LanTargets::from_networks([(Ipv4Addr::new(192, 168, 1, 5), 24)]);
        let state = DiscoveryState::new();
        let reach = Reach { lan: &lan, reported: &state.memory().reported };
        let locations = replies(&[
            "http://10.0.5.20:1400/xml/device_description.xml",
            // The same address again, on another port: already reported.
            "http://10.0.5.20:49152/description.xml",
            "http://192.168.1.5:5901/",
        ]);
        assert!(fetchable_locations(&locations, reach).is_empty());
        // Both targets are in the log once; the next scan adds no line.
        let first_time = |target: &str| state.memory().reported.once(target, || "probe".into());
        assert!(!first_time("10.0.5.20"));
        assert!(!first_time("192.168.1.5"));
        assert!(fetchable_locations(&locations, reach).is_empty());
        // Discovery moving to another network starts afresh.
        state.clear();
        assert!(first_time("10.0.5.20"));
    }

    #[test]
    fn refusal_lines_name_the_target_and_what_to_do() {
        let lan = LanTargets::from_networks([(Ipv4Addr::new(192, 168, 1, 5), 24)]);
        let line = |url: &str| lan.check_url(url).unwrap_err().line(url, "from an SSDP reply by 192.168.1.30");
        assert_eq!(
            line("http://10.0.5.20:1400/xml/device_description.xml"),
            "Not contacting 10.0.5.20 (from an SSDP reply by 192.168.1.30): it isn't on this PC's networks. \
             To use a speaker there, add it by address (\"Speaker missing?\" in the window, then \"Add a speaker by its address\")."
        );
        for this_pc in ["http://192.168.1.5:1400/", "http://127.0.0.1:1400/"] {
            assert!(
                line(this_pc).ends_with("To use a speaker running on this PC, add it by address (\"Speaker missing?\" in the window, then \"Add a speaker by its address\")."),
                "{this_pc}"
            );
        }
        assert!(line("http://kitchen.local:1400/").starts_with("Not contacting \"kitchen.local\""));
        // An address that names no device: nothing to add.
        assert!(line("http://239.255.255.250:1900/").ends_with("it isn't a device's address."));
    }

    fn description(zgt: &str, avt: &str, avt_events: &str, rc_events: &str) -> String {
        format!(
            r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><device>
<friendlyName>Living Room</friendlyName><modelName>One</modelName><UDN>uuid:RINCON_A</UDN>
<serviceList>
<service><serviceType>urn:schemas-upnp-org:service:ZoneGroupTopology:1</serviceType><controlURL>{zgt}</controlURL><eventSubURL>/ZoneGroupTopology/Event</eventSubURL></service>
</serviceList>
<deviceList><device><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>{avt}</controlURL><eventSubURL>{avt_events}</eventSubURL></service>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>MediaRenderer/RenderingControl/Control</controlURL><eventSubURL>{rc_events}</eventSubURL></service>
</serviceList></device></deviceList>
</device></root>"#
        )
    }

    #[test]
    fn every_service_reference_uses_the_declared_base_and_the_description_host() {
        let ip = "192.168.1.10".parse().unwrap();
        let location = "http://192.168.1.10/nested/device.xml";
        let xml = description("topology", "transport", "events", "volume-events")
            .replacen("<device>", "<URLBase>../api/v1/</URLBase><device>", 1);
        for policy in [ServiceUrls::AsGiven, ServiceUrls::OnItsHost(None)] {
            let r = parse_device_description(&xml, location, ip, policy).unwrap();
            for service in [Some(r.av_transport_control_url), r.av_transport_event_url,
                r.rendering_control_control_url, r.rendering_control_event_url, r.zone_group_topology_control_url] {
                assert!(service.unwrap().starts_with("http://192.168.1.10/api/v1/"));
            }
        }
        let foreign = xml.replace("../api/v1/", "//other.local/api/");
        assert!(parse_device_description(&foreign, location, ip, ServiceUrls::OnItsHost(None)).is_err());
        let r = parse_device_description(&foreign, location, ip, ServiceUrls::AsGiven).unwrap();
        assert_eq!(r.av_transport_control_url, "http://other.local/api/transport");
    }

    #[test]
    fn volume_services_are_optional_for_manual_and_discovered_playback() {
        let location = "http://192.168.1.10/device.xml";
        for event in ["", "/events", "http://other.local/events"] {
            let xml = description("/topology", "/play", "", event)
                .replace("<controlURL>MediaRenderer/RenderingControl/Control</controlURL>", "");
            for policy in [ServiceUrls::AsGiven, ServiceUrls::OnItsHost(None)] {
                let r = parse_device_description(&xml, location, "192.168.1.10".parse().unwrap(), policy).unwrap();
                assert!(r.rendering_control_control_url.is_none());
                assert_eq!(r.av_transport_control_url, "http://192.168.1.10/play");
                assert_eq!(r.volume_event_url().is_some(), !event.is_empty() &&
                    (!event.starts_with("http") || matches!(policy, ServiceUrls::AsGiven)));
            }
        }
    }

    #[test]
    fn service_urls_stay_on_the_device() {
        let base = "http://192.168.1.10:1400";
        let ip: IpAddr = "192.168.1.10".parse().unwrap();
        // Relative and same-host absolute URLs (any port) are used.
        let ok = description(
            "/ZoneGroupTopology/Control",
            "http://192.168.1.10:1401/MediaRenderer/AVTransport/Control",
            "//127.0.0.1/still/a/path/on/the/device",
            "/MediaRenderer/RenderingControl/Event",
        );
        let r = parse_device_description(&ok, base, ip, ServiceUrls::OnItsHost(None)).unwrap();
        assert_eq!(r.zone_group_topology_control_url.as_deref(), Some("http://192.168.1.10:1400/ZoneGroupTopology/Control"));
        assert_eq!(r.av_transport_control_url, "http://192.168.1.10:1401/MediaRenderer/AVTransport/Control");
        assert_eq!(r.rendering_control_control_url.as_deref(), Some("http://192.168.1.10:1400/MediaRenderer/RenderingControl/Control"));
        assert!(r.av_transport_event_url.is_none());

        // An optional service on another host is dropped; the device stays.
        let r = parse_device_description(
            &description(
                "HTTP://127.0.0.1:1400/ZoneGroupTopology/Control",
                "/MediaRenderer/AVTransport/Control",
                "http://192.168.1.66/MediaRenderer/AVTransport/Event",
                "/MediaRenderer/RenderingControl/Event",
            ),
            base,
            ip,
            ServiceUrls::OnItsHost(None),
        )
        .unwrap();
        assert_eq!(r.zone_group_topology_control_url, None);
        assert_eq!(r.av_transport_event_url, None);

        // A required one on another host: not a usable renderer.
        for (avt, rc_events) in [
            ("http://127.0.0.1:9/x", "/MediaRenderer/RenderingControl/Event"),
            ("https://localhost/MediaRenderer/AVTransport/Control", "/MediaRenderer/RenderingControl/Event"),
        ] {
            let xml = description("/ZoneGroupTopology/Control", avt, "/e", rc_events);
            assert!(parse_device_description(&xml, base, ip, ServiceUrls::OnItsHost(None)).is_err(), "{avt} {rc_events}");
        }
    }

    #[test]
    fn ignored_service_urls_are_reported_once_per_device() {
        let ip: IpAddr = "192.168.1.10".parse().unwrap();
        let reported = Reported::default();
        let foreign_events = description(
            "/ZoneGroupTopology/Control",
            "/MediaRenderer/AVTransport/Control",
            "http://192.168.1.66/MediaRenderer/AVTransport/Event",
            "/MediaRenderer/RenderingControl/Event",
        );
        let parse = |xml: &str, base: &str| {
            parse_device_description(xml, base, ip, ServiceUrls::OnItsHost(Some(&reported))).unwrap();
        };
        // Every scan reads the description again; one report.
        parse(&foreign_events, "http://192.168.1.10:1400");
        parse(&foreign_events, "http://192.168.1.10:1400");
        assert_eq!(reported.len(), 1);
        // Another device with the same fault: its own report.
        parse(&foreign_events, "http://192.168.1.11:1400");
        assert_eq!(reported.len(), 2);
        // Nothing ignored: nothing reported.
        let clean = description(
            "/ZoneGroupTopology/Control",
            "/MediaRenderer/AVTransport/Control",
            "/MediaRenderer/AVTransport/Event",
            "/MediaRenderer/RenderingControl/Event",
        );
        parse(&clean, "http://192.168.1.12:1400");
        assert_eq!(reported.len(), 2);
    }

    #[test]
    fn a_speaker_added_by_address_keeps_service_urls_on_other_hosts() {
        // The user typed http://kitchen.local:1400/...; the description is
        // fetched from the address that name resolves to, and names the
        // speaker by its host name and by another of its addresses.
        let base = "http://192.168.1.10:1400";
        let ip: IpAddr = "192.168.1.10".parse().unwrap();
        let xml = description(
            "/ZoneGroupTopology/Control",
            "http://kitchen.local:1400/MediaRenderer/AVTransport/Control",
            "http://192.168.7.10:1400/MediaRenderer/AVTransport/Event",
            "http://kitchen.local:1400/MediaRenderer/RenderingControl/Event",
        );
        let r = parse_device_description(&xml, base, ip, ServiceUrls::AsGiven).unwrap();
        assert_eq!(r.av_transport_control_url, "http://kitchen.local:1400/MediaRenderer/AVTransport/Control");
        assert_eq!(r.av_transport_event_url.as_deref(), Some("http://192.168.7.10:1400/MediaRenderer/AVTransport/Event"));
        assert_eq!(r.rendering_control_event_url.as_deref(), Some("http://kitchen.local:1400/MediaRenderer/RenderingControl/Event"));
        assert_eq!(r.rendering_control_control_url.as_deref(), Some("http://192.168.1.10:1400/MediaRenderer/RenderingControl/Control"));
        // The same description from discovery is no usable renderer.
        assert!(parse_device_description(&xml, base, ip, ServiceUrls::OnItsHost(None)).is_err());
    }

    #[test]
    fn the_connection_manager_is_the_one_beside_the_av_transport() {
        // A Sonos-like layout: the root device holds the topology, an
        // embedded MediaServer has a ConnectionManager of its own, and the
        // MediaRenderer holds AVTransport, RenderingControl and its own.
        let xml = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><device>
<friendlyName>Living Room</friendlyName><UDN>uuid:RINCON_A</UDN>
<serviceList><service><serviceType>urn:schemas-upnp-org:service:ZoneGroupTopology:1</serviceType><controlURL>/ZoneGroupTopology/Control</controlURL><eventSubURL>/ZoneGroupTopology/Event</eventSubURL></service></serviceList>
<deviceList>
<device><serviceList><service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/MediaServer/ConnectionManager/Control</controlURL><eventSubURL>/MediaServer/ConnectionManager/Event</eventSubURL></service></serviceList></device>
<device><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/MediaRenderer/ConnectionManager/Control</controlURL><eventSubURL>/MediaRenderer/ConnectionManager/Event</eventSubURL></service>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/MediaRenderer/AVTransport/Control</controlURL><eventSubURL>/MediaRenderer/AVTransport/Event</eventSubURL></service>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/MediaRenderer/RenderingControl/Control</controlURL><eventSubURL>/MediaRenderer/RenderingControl/Event</eventSubURL></service>
</serviceList></device>
</deviceList></device></root>"#;
        let ip: IpAddr = "192.168.1.10".parse().unwrap();
        let base = "http://192.168.1.10:1400";
        let r = parse_device_description(xml, base, ip, ServiceUrls::OnItsHost(None)).unwrap();
        assert_eq!(r.connection_manager_control_url.as_deref(), Some("http://192.168.1.10:1400/MediaRenderer/ConnectionManager/Control"));
        assert!(r.is_sonos());
        // One on another host is left out, as other service URLs are.
        let elsewhere = xml.replace("/MediaRenderer/ConnectionManager/Control", "http://192.168.1.66/cm");
        let r = parse_device_description(&elsewhere, base, ip, ServiceUrls::OnItsHost(None)).unwrap();
        assert_eq!(r.connection_manager_control_url, None);
        // A renderer without one.
        let r = parse_device_description(&served_description(), base, ip, ServiceUrls::OnItsHost(None)).unwrap();
        assert_eq!(r.connection_manager_control_url, None);
        let plain = crate::fake_renderer::renderer_description("Den Amp", &["ConnectionManager"]);
        let r = parse_device_description(&plain, base, ip, ServiceUrls::OnItsHost(None)).unwrap();
        assert_eq!(r.connection_manager_control_url.as_deref(), Some("http://192.168.1.10:1400/ConnectionManager/Control"));
        assert!(!r.is_sonos());
    }

    #[test]
    fn a_connection_manager_on_another_host_is_left_out_without_advice() {
        // The renderer plays without it, so adding it by address isn't the
        // answer: no report, and no URL.
        let xml = crate::fake_renderer::renderer_description("Den Amp", &["ConnectionManager"])
            .replace("<controlURL>/ConnectionManager/Control</controlURL>", "<controlURL>http://192.168.1.66/cm</controlURL>");
        let reported = Reported::default();
        let ip: IpAddr = "192.168.1.10".parse().unwrap();
        let r = parse_device_description(&xml, "http://192.168.1.10:1400", ip, ServiceUrls::OnItsHost(Some(&reported))).unwrap();
        assert_eq!(r.connection_manager_control_url, None);
        assert_eq!(reported.len(), 0);
    }

    // ---- fetching a description from a device ---------------------------

    use crate::fake_renderer::{FakeRenderer, Reply};

    fn served_description() -> String {
        description(
            "/ZoneGroupTopology/Control",
            "/MediaRenderer/AVTransport/Control",
            "/MediaRenderer/AVTransport/Event",
            "/MediaRenderer/RenderingControl/Event",
        )
    }

    #[test]
    fn relative_transport_controls_use_the_manual_description_directory() {
        let xml = description("/topology", "AVTransport/Control", "/events", "/volume-events");
        let fake = FakeRenderer::start(move |_| Reply::ok(&xml));
        let r = fetch_and_parse_device(&fake.url("/upnp/description.xml"), Duration::from_secs(3), ServiceUrls::AsGiven).unwrap();
        assert_eq!(r.av_transport_control_url, fake.url("/upnp/AVTransport/Control"));
    }

    #[test]
    fn playback_controls_work_without_a_volume_event_subscription() {
        let xml = served_description().replace("<eventSubURL>/MediaRenderer/RenderingControl/Event</eventSubURL>", "");
        for urls in [ServiceUrls::AsGiven, ServiceUrls::OnItsHost(None)] {
            let r = parse_device_description(&xml, "http://192.168.1.10:1400", "192.168.1.10".parse().unwrap(), urls)
                .expect("playback only needs the advertised controls");
            assert_eq!(r.av_transport_control_url, "http://192.168.1.10:1400/MediaRenderer/AVTransport/Control");
        }
    }

    #[test]
    fn a_description_is_complete_at_its_length_on_a_connection_left_open() {
        let xml = served_description();
        let fake = FakeRenderer::start(move |_| Reply::ok(&xml).then_hold_open());
        let start = Instant::now();
        let r = fetch_and_parse_device(&fake.url("/xml/device_description.xml"), Duration::from_secs(3), ServiceUrls::OnItsHost(None))
            .expect("the whole description arrived");
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        assert_eq!(r.friendly_name, "Living Room");
        assert_eq!(r.av_transport_control_url, fake.url("/MediaRenderer/AVTransport/Control"));
        // Still asked for as HTTP/1.0, as devices have always been asked.
        let req = fake.next_request(Duration::from_secs(5)).unwrap();
        let port = fake.addr().port();
        assert_eq!(
            String::from_utf8_lossy(&req.raw),
            format!(
                "GET /xml/device_description.xml HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: stream-to-speaker/0.1\r\n\
                 Connection: close\r\nAccept: text/xml, application/xml, */*\r\n\r\n"
            )
        );
    }

    #[test]
    fn a_description_answered_with_an_error_status_says_so() {
        let fake = FakeRenderer::start(|_| {
            Reply::status(404, "Not Found", &[("Content-Type", "text/html")], "<html><body>no such page</body></html>")
        });
        let e = fetch_and_parse_device(&fake.url("/desc.xml"), Duration::from_secs(3), ServiceUrls::OnItsHost(None))
            .expect_err("a 404 page is no description");
        let e = format!("{e:#}");
        assert!(e.contains("404"), "{e}");
        assert!(!e.contains("parsing device XML"), "{e}");
    }
}
