//! GENA — Generic Event Notification Architecture — subscriber.
//!
//! We SUBSCRIBE to the renderer's RenderingControl event URL and ask it to
//! POST NOTIFY messages back to our own HTTP server.  When notifications
//! arrive (delivered via the callback in `http_server.rs`), the body looks
//! like:
//!
//! ```xml
//! <e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0">
//!   <e:property>
//!     <LastChange>&lt;Event ...&gt;&lt;/Event&gt;</LastChange>
//!   </e:property>
//! </e:propertyset>
//! ```
//!
//! The `<LastChange>` payload is itself an XML document (entity-encoded);
//! we decode it and pull out Volume / Mute changes.

use anyhow::{anyhow, Context, Result};
use log::{debug, info, warn};
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::device_http::{self, Limits, Response, Version};
use crate::stream_gate::canonical_ip;

/// A simple Volume / Mute change decoded from a LastChange notification.
#[derive(Debug, Clone)]
pub struct RenderingChange {
    pub volume: Option<u32>,
    pub mute: Option<bool>,
}

/// Holds a live subscription's identifier so it can be RENEWed.
#[derive(Debug, Clone)]
pub struct SubscriptionState {
    pub sid: String,
    pub timeout_secs: u64,
    pub event_url: String,
    /// Wall-clock instant when we last renewed; the renewer thread uses
    /// this to schedule the next renew.
    pub last_renew: Instant,
}

// -----------------------------------------------------------------------------
// Live-subscription registry
// -----------------------------------------------------------------------------

/// How an incoming NOTIFY relates to the subscriptions we hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyAdmission {
    /// SID and source address match a live subscription.
    Live,
    /// Unknown SID, but a SUBSCRIBE to this address is in flight — the
    /// publisher's initial event can race our reading of the SID from
    /// the SUBSCRIBE response. Worth waiting briefly for.
    Pending,
    /// Neither: not one of ours.
    Unknown,
}

#[derive(Default)]
struct RegistryInner {
    /// (SID, publisher addresses) of every live subscription.
    live: Vec<(String, Vec<IpAddr>, Instant)>,
    /// (token, publisher addresses) of SUBSCRIBEs still in flight.
    pending: Vec<(u64, Vec<IpAddr>)>,
    next_token: u64,
}

/// Every GENA subscription this process holds, keyed by SID together
/// with the publisher's address. The HTTP server accepts a NOTIFY only
/// when both match, so a LAN host can't inject volume/mute events by
/// guessing the callback path.
#[derive(Default)]
pub struct SubscriptionRegistry {
    inner: Mutex<RegistryInner>,
    changed: Condvar,
}

impl SubscriptionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Note a SUBSCRIBE about to be sent to `publisher`. Pass the token
    /// to [`Self::finish_subscribe`] once the response is in.
    pub(crate) fn begin_subscribe(&self, publisher: Vec<IpAddr>) -> u64 {
        let mut g = self.inner.lock().unwrap();
        g.next_token += 1;
        let token = g.next_token;
        let publisher = publisher.into_iter().map(canonical_ip).collect();
        g.pending.push((token, publisher));
        token
    }

    /// Resolve an in-flight SUBSCRIBE: registers `sid` (if it succeeded)
    /// for the addresses given to [`Self::begin_subscribe`].
    pub(crate) fn finish_subscribe(&self, token: u64, lease: Option<(&str, Instant)>) {
        let mut g = self.inner.lock().unwrap();
        if let Some(pos) = g.pending.iter().position(|(t, _)| *t == token) {
            let (_, ips) = g.pending.remove(pos);
            if let Some((sid, until)) = lease {
                g.live.retain(|(s, _, _)| s != sid);
                g.live.push((sid.to_string(), ips, until));
            }
        }
        drop(g);
        self.changed.notify_all();
    }

    pub(crate) fn remove(&self, sid: &str) {
        self.inner.lock().unwrap().live.retain(|(s, _, _)| s != sid);
        self.changed.notify_all();
    }

    fn renew(&self, sid: &str, until: Instant) {
        if let Some(entry) = self.inner.lock().unwrap().live.iter_mut().find(|(s, _, _)| s == sid) {
            entry.2 = until;
        }
    }

    pub fn check(&self, sid: &str, peer: IpAddr) -> NotifyAdmission {
        let g = self.inner.lock().unwrap();
        Self::check_locked(&g, sid, canonical_ip(peer), Instant::now())
    }

    fn check_locked(g: &RegistryInner, sid: &str, peer: IpAddr, now: Instant) -> NotifyAdmission {
        if g.live.iter().any(|(s, ips, until)| s == sid && ips.contains(&peer) && now < *until) {
            NotifyAdmission::Live
        } else if g.pending.iter().any(|(_, ips)| ips.contains(&peer)) {
            NotifyAdmission::Pending
        } else {
            NotifyAdmission::Unknown
        }
    }

    /// Like [`Self::check`], but while the answer is `Pending` wait (up to
    /// `timeout`) for the in-flight SUBSCRIBE to resolve. True only for a
    /// live match.
    pub fn wait_live(&self, sid: &str, peer: IpAddr, timeout: Duration) -> bool {
        let peer = canonical_ip(peer);
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock().unwrap();
        loop {
            match Self::check_locked(&g, sid, peer, Instant::now()) {
                NotifyAdmission::Live => return true,
                NotifyAdmission::Unknown => return false,
                NotifyAdmission::Pending => {}
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = self.changed.wait_timeout(g, deadline - now).unwrap().0;
        }
    }
}

/// The process-wide registry used by [`GenaManager`] and the HTTP
/// server's NOTIFY route.
pub fn registry() -> &'static SubscriptionRegistry {
    static REGISTRY: OnceLock<SubscriptionRegistry> = OnceLock::new();
    REGISTRY.get_or_init(SubscriptionRegistry::new)
}

thread_local! {
    /// The subscription and publisher of the NOTIFY being handed to the
    /// app's callback on this thread (see [`delivering`]).
    static DELIVERY: std::cell::RefCell<Option<(String, IpAddr)>> = const { std::cell::RefCell::new(None) };
}

/// Run `f`, the app's NOTIFY callback, for an event the registry admitted:
/// one on the live subscription `sid`, sent from `publisher`, the address
/// that subscription was made with. [`delivery`] tells `f` which.
pub fn delivering<R>(sid: &str, publisher: IpAddr, f: impl FnOnce() -> R) -> R {
    DELIVERY.with(|d| *d.borrow_mut() = Some((sid.to_string(), canonical_ip(publisher))));
    let r = f();
    DELIVERY.with(|d| *d.borrow_mut() = None);
    r
}

/// The subscription and publisher of the admitted NOTIFY whose callback
/// runs now; `None` outside one.
pub fn delivery() -> Option<(String, IpAddr)> {
    DELIVERY.with(|d| d.borrow().clone())
}

/// Addresses the publisher behind `event_url` can send NOTIFYs from:
/// the event URL's host (an IP literal for every renderer we know of;
/// a name is resolved).
fn publisher_addresses(event_url: &str) -> Vec<IpAddr> {
    let Ok(url) = url::Url::parse(event_url) else {
        return Vec::new();
    };
    match url.host() {
        Some(url::Host::Ipv4(v4)) => vec![IpAddr::V4(v4)],
        Some(url::Host::Ipv6(v6)) => vec![IpAddr::V6(v6)],
        Some(url::Host::Domain(name)) => (name, url.port().unwrap_or(80))
            .to_socket_addrs()
            .map(|it| it.map(|a| a.ip()).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// Manager that keeps a subscription alive in the background and parses
/// incoming notifies.
pub struct GenaManager {
    state: Mutex<Option<SubscriptionState>>,
    /// Public callback URL the renderer should call back on.
    callback_url: String,
    /// Set by [`GenaManager::unsubscribe`]; stops the renewer and keeps
    /// it from re-subscribing a speaker we've moved away from.
    closed: AtomicBool,
    /// Wakes the renewer when the subscription closes, so its thread ends
    /// with the session instead of sleeping out the renewal interval.
    wake: Condvar,
    #[cfg(test)]
    waiting: AtomicBool,
}

impl GenaManager {
    pub fn new(callback_url: String) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(None),
            callback_url,
            closed: AtomicBool::new(false),
            wake: Condvar::new(),
            #[cfg(test)]
            waiting: AtomicBool::new(false),
        })
    }

    /// SUBSCRIBE to `event_url`. Returns the SID assigned by the renderer.
    pub fn subscribe(&self, event_url: &str) -> Result<String> {
        if self.closed.load(Ordering::Acquire) {
            return Err(anyhow!("subscription closed"));
        }
        let reg = registry();
        let token = reg.begin_subscribe(publisher_addresses(event_url));
        let requested = Instant::now();
        let result = http_subscribe(event_url, &self.callback_url, 1800);
        let (sid, timeout) = match result {
            Ok(lease) => lease,
            Err(err) => {
                reg.finish_subscribe(token, None);
                return Err(err);
            }
        };
        {
            let mut state = self.state.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                reg.finish_subscribe(token, None);
                drop(state);
                let _ = http_unsubscribe(event_url, &sid);
                return Err(anyhow!("subscription closed"));
            }
            if let Some(old) = state.as_ref().filter(|old| old.sid != sid) {
                reg.remove(&old.sid);
            }
            *state = Some(SubscriptionState {
                sid: sid.clone(), timeout_secs: timeout, event_url: event_url.to_owned(), last_renew: requested,
            });
            reg.finish_subscribe(token, Some((&sid, requested + admitted_for(timeout))));
        }
        info!("GENA subscribed: sid={} timeout={}s", sid, timeout);
        Ok(sid)
    }

    /// The live subscription's SID, if there is one.
    pub fn sid(&self) -> Option<String> {
        self.state.lock().unwrap().as_ref().map(|s| s.sid.clone())
    }

    /// The URL the publisher calls back on.
    pub fn callback_url(&self) -> &str {
        &self.callback_url
    }

    /// Background renewer loop. Renews well before the timeout expires.
    /// Exits once [`GenaManager::unsubscribe`] has run.
    pub fn spawn_renewer(self: Arc<Self>) {
        let _ = self.spawn_renewer_on(thread::Builder::new());
    }

    /// [`Self::spawn_renewer`] on a thread `builder` makes. One that can't
    /// be made is said in the log: the subscription then runs out at the
    /// speaker's timeout and its events stop, and the session goes on.
    fn spawn_renewer_on(self: Arc<Self>, builder: thread::Builder) -> Option<thread::JoinHandle<()>> {
        let spawned = builder
            .name("stream-to-speaker-gena-renew".to_string())
            .spawn(move || loop {
                {
                    let mut st = self.state.lock().unwrap();
                    // Renew at three quarters of what the speaker granted.
                    let until = st.as_ref().map_or_else(|| Instant::now() + Duration::from_secs(60), |s| {
                        s.last_renew + renew_after(s.timeout_secs)
                    });
                    while !self.closed.load(Ordering::Acquire) {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        #[cfg(test)]
                        self.waiting.store(true, Ordering::Release);
                        st = self.wake.wait_timeout(st, left).unwrap().0;
                    }
                }
                if self.closed.load(Ordering::Acquire) {
                    return;
                }

                let snapshot = self.state.lock().unwrap().clone();
                if let Some(s) = snapshot {
                    let requested = Instant::now();
                    match http_renew(&s.event_url, &s.sid, 1800) {
                        Ok(timeout) => {
                            let mut st = self.state.lock().unwrap();
                            if let Some(s) = st.as_mut().filter(|current| current.sid == s.sid && current.last_renew == s.last_renew) {
                                registry().renew(&s.sid, requested + admitted_for(timeout));
                                s.timeout_secs = timeout;
                                s.last_renew = requested;
                            }
                            debug!("GENA renewed sid={} timeout={}s", s.sid, timeout);
                        }
                        Err(e) => {
                            if self.closed.load(Ordering::Acquire) {
                                return;
                            }
                            warn!("GENA renew failed: {}; re-subscribing", e);
                            if self.subscribe(&s.event_url).is_err() {
                                let guard = self.state.lock().unwrap();
                                let _ = self.wake.wait_timeout_while(guard, Duration::from_secs(5),
                                    |_| !self.closed.load(Ordering::Acquire)).unwrap();
                            }
                        }
                    }
                }
            });
        spawned.map_err(|e| {
            warn!("GENA: couldn't start renewing the subscription ({}); its events stop when it runs out", e);
        }).ok()
    }

    /// UNSUBSCRIBE on shutdown / speaker switch.  Best-effort. NOTIFYs
    /// carrying the old SID are refused from here on.
    pub fn unsubscribe(&self) {
        let st = {
            let mut guard = self.state.lock().unwrap();
            self.closed.store(true, Ordering::Release);
            if let Some(s) = guard.as_ref() { registry().remove(&s.sid); }
            self.wake.notify_all();
            guard.take()
        };
        if let Some(s) = st {
            let _ = http_unsubscribe(&s.event_url, &s.sid);
        }
    }
}

/// How long a subscription for one event asks to last: it ends as soon as
/// that event is in (see [`subscribe_once`]).
const ONE_EVENT_SECS: u64 = 60;

/// SUBSCRIBE to `event_url` for the event its publisher sends on
/// subscribing, which carries every evented value. `named` learns the SID
/// before a NOTIFY on it can be admitted, so the event can't arrive before
/// anyone waits for it. End the subscription with [`end_subscription`].
pub(crate) fn subscribe_once(event_url: &str, callback_url: &str, named: impl FnOnce(&str)) -> Result<String> {
    let reg = registry();
    let token = reg.begin_subscribe(publisher_addresses(event_url));
    let requested = Instant::now();
    let result = http_subscribe(event_url, callback_url, ONE_EVENT_SECS);
    if let Ok((sid, _)) = &result {
        named(sid);
    }
    reg.finish_subscribe(token, result.as_ref().ok().map(|(sid, secs)| (sid.as_str(), requested + Duration::from_secs(*secs))));
    result.map(|(sid, _)| sid)
}

/// End a subscription [`subscribe_once`] made: NOTIFYs on it are refused
/// from now on.
pub(crate) fn end_subscription(event_url: &str, sid: &str) {
    registry().remove(sid);
    if let Err(e) = http_unsubscribe(event_url, sid) {
        debug!("GENA unsubscribe of {} failed: {:#}", sid, e);
    }
}

/// Parse a NOTIFY body for volume/mute changes. Handles both shapes we
/// subscribe to:
///
///  * RenderingControl — a `LastChange` property whose text is an
///    entity-encoded XML document with `<Volume>` / `<Mute>` elements;
///  * GroupRenderingControl (Sonos group volume) — flat `<GroupVolume>`
///    / `<GroupMute>` properties, no LastChange wrapper.
///
/// Returns None if we can't extract anything useful (which is fine —
/// we'll just ignore the notify).
pub fn parse_rendering_notify(body: &str) -> Option<RenderingChange> {
    let Some(lc) = find_tag_text(body, "LastChange") else {
        // GroupRenderingControl notifies carry flat properties.
        let volume = find_tag_text(body, "GroupVolume").and_then(|v| v.trim().parse::<u32>().ok());
        let mute = find_tag_text(body, "GroupMute")
            .map(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"));
        if volume.is_none() && mute.is_none() {
            return None;
        }
        return Some(RenderingChange { volume, mute });
    };
    // LastChange is XML-encoded inside the text node.
    let decoded = decode_xml_text(&lc);

    // Decoded looks like:
    // <Event xmlns="urn:schemas-upnp-org:metadata-1-0/AVT_RCS">
    //   <InstanceID val="0">
    //     <Volume channel="Master" val="42"/>
    //     <Mute channel="Master" val="0"/>
    //   </InstanceID>
    // </Event>
    let mut volume: Option<u32> = None;
    let mut mute: Option<bool> = None;

    if let Ok(doc) = roxmltree::Document::parse(&decoded) {
        for node in doc.descendants() {
            let name = node.tag_name().name();
            if name == "Volume" {
                // Prefer Master channel; if no channel attr at all, accept.
                let channel = node.attribute("channel").unwrap_or("Master");
                if channel.eq_ignore_ascii_case("Master") {
                    if let Some(v) = node.attribute("val").and_then(|s| s.parse::<u32>().ok()) {
                        volume = Some(v);
                    }
                }
            } else if name == "Mute" {
                let channel = node.attribute("channel").unwrap_or("Master");
                if channel.eq_ignore_ascii_case("Master") {
                    if let Some(v) = node.attribute("val") {
                        mute = Some(v == "1" || v.eq_ignore_ascii_case("true"));
                    }
                }
            }
        }
    }

    if volume.is_none() && mute.is_none() {
        None
    } else {
        Some(RenderingChange { volume, mute })
    }
}

/// What an AVTransport NOTIFY says about the speaker's transport.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransportChange {
    /// `TransportState`: "PLAYING", "STOPPED", "TRANSITIONING", …
    pub state: Option<String>,
    /// `AVTransportURI`: what the speaker was told to play.
    pub uri: Option<String>,
    /// The title in the metadata given with it (`AVTransportURIMetaData`,
    /// else `CurrentTrackMetaData`): another PC that plays there through
    /// this app names itself in it.
    pub title: Option<String>,
}

/// Parse an AVTransport NOTIFY (a `LastChange` document with
/// `<TransportState val=…/>` and `<AVTransportURI val=…/>`). None when it
/// carries neither.
pub fn parse_transport_notify(body: &str) -> Option<TransportChange> {
    let lc = find_tag_text(body, "LastChange")?;
    let decoded = decode_xml_text(&lc);
    let doc = roxmltree::Document::parse(&decoded).ok()?;
    let mut change = TransportChange::default();
    let mut track_title = None;
    for node in doc.descendants() {
        match node.tag_name().name() {
            "TransportState" => change.state = node.attribute("val").map(str::to_string),
            "AVTransportURI" => change.uri = node.attribute("val").map(str::to_string),
            "AVTransportURIMetaData" => change.title = node.attribute("val").and_then(didl_title),
            "CurrentTrackMetaData" => track_title = node.attribute("val").and_then(didl_title),
            _ => {}
        }
    }
    if change.title.is_none() {
        change.title = track_title;
    }
    (change.state.is_some() || change.uri.is_some()).then_some(change)
}

/// The `dc:title` of a DIDL-Lite document; None when there is none.
fn didl_title(didl: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(didl).ok()?;
    let title = doc.descendants().find(|n| n.tag_name().name() == "title")?.text()?.trim();
    (!title.is_empty()).then(|| title.to_string())
}

// -----------------------------------------------------------------------------
// HTTP-level helpers
// -----------------------------------------------------------------------------

/// How long a SUBSCRIBE may take, from the request to its whole answer.
pub(crate) const SUBSCRIBE_DEADLINE: Duration = Duration::from_secs(10);

/// SUBSCRIBE and its renewals, answered with headers only. A renderer
/// that has just been told to play may take a few seconds over it.
const SUBSCRIBE_LIMITS: Limits = Limits {
    connect: Duration::from_secs(5),
    deadline: SUBSCRIBE_DEADLINE,
    max_bytes: 64 * 1024,
};

/// UNSUBSCRIBE, sent when moving on from a speaker: best-effort.
const UNSUBSCRIBE_LIMITS: Limits = Limits { deadline: Duration::from_secs(5), ..SUBSCRIBE_LIMITS };

/// The soonest a subscription is renewed after it was made or renewed,
/// however short a time the speaker grants it for: a speaker that grants
/// a second isn't asked many times a second.
const LEAST_RENEW_SECS: u64 = 5;

/// How long after a subscription was made or renewed the app renews it:
/// at three quarters of the `granted` seconds.
fn renew_after(granted: u64) -> Duration {
    Duration::from_millis(granted.saturating_mul(750).max(LEAST_RENEW_SECS * 1000))
}

/// For how long events of a subscription granted for `granted` seconds are
/// taken: that long, and until the soonest renewal at least.
fn admitted_for(granted: u64) -> Duration {
    Duration::from_secs(granted.max(LEAST_RENEW_SECS))
}

/// The seconds a speaker granted, from its answer's TIMEOUT header
/// ("Second-1800"; "Second-infinite" and a missing header count as what
/// was `asked` for): never more than was asked for, a second at least.
fn granted(header: Option<&str>, asked: u64) -> u64 {
    header.and_then(|t| t.trim().strip_prefix("Second-").and_then(|s| s.parse::<u64>().ok()))
        .unwrap_or(asked).min(asked).max(1)
}

fn http_subscribe(event_url: &str, callback_url: &str, timeout_secs: u64) -> Result<(String, u64)> {
    let resp = do_request(
        event_url,
        "SUBSCRIBE",
        &[
            ("CALLBACK", format!("<{}>", callback_url)),
            ("NT", "upnp:event".to_string()),
            ("TIMEOUT", format!("Second-{}", timeout_secs)),
        ],
        &SUBSCRIBE_LIMITS,
    )?;
    let sid = resp.header("SID").ok_or_else(|| anyhow!("SID missing in subscribe response"))?.to_string();
    Ok((sid, granted(resp.header("TIMEOUT"), timeout_secs)))
}

fn http_renew(event_url: &str, sid: &str, timeout_secs: u64) -> Result<u64> {
    let resp = do_request(
        event_url,
        "SUBSCRIBE",
        &[
            ("SID", sid.to_string()),
            ("TIMEOUT", format!("Second-{}", timeout_secs)),
        ],
        &SUBSCRIBE_LIMITS,
    )?;
    // Some speakers leave the SID out of this answer; one that names
    // another subscription didn't renew this one.
    if resp.header("SID").map(str::trim).is_some_and(|named| named != sid) {
        return Err(anyhow!("the speaker answered the renewal with another subscription's ID"));
    }
    Ok(granted(resp.header("TIMEOUT"), timeout_secs))
}

fn http_unsubscribe(event_url: &str, sid: &str) -> Result<()> {
    do_request(event_url, "UNSUBSCRIBE", &[("SID", sid.to_string())], &UNSUBSCRIBE_LIMITS)?;
    Ok(())
}

/// A GENA request (no body) and its answer, which must be `200`.
fn do_request(url_str: &str, method: &str, extra_headers: &[(&str, String)], limits: &Limits) -> Result<Response> {
    let mut headers: Vec<(&str, &str)> = extra_headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    headers.extend([("Content-Length", "0"), ("Connection", "close"), ("User-Agent", device_http::USER_AGENT)]);
    let request = device_http::Request {
        method,
        url: url_str,
        version: Version::Http11,
        headers: &headers,
        body: b"",
    };
    let resp = device_http::exchange(&request, limits).with_context(|| format!("{} {}", method, url_str))?;
    if resp.status != 200 {
        return Err(anyhow!("{} {} failed: {}", method, url_str, resp.status_text()));
    }
    Ok(resp)
}

/// Pull the raw (still escaped) content between the first `<tag>...</tag>`
/// pair; [`decode_xml_text`] turns it into text. Also used by upnp.rs for
/// the ZoneGroupState payload.
pub(crate) fn find_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let i = xml.find(&open)?;
    let after = &xml[i + open.len()..];
    let j = after.find(&close)?;
    Some(after[..j].to_string())
}

/// Decode element content taken out by [`find_tag_text`] the way an XML
/// parser reads character data: entity and character references (`&amp;`,
/// `&#252;`, `&#xFC;`) and CDATA sections become the characters they stand
/// for, and all other text (any script, emoji, typographic punctuation) is
/// kept as it is. The decoding is roxmltree's own, so it agrees with the
/// parse of the decoded document that follows.
///
/// Content that is not plain character data is returned unchanged, for the
/// caller's own parse to judge: child elements (a renderer that writes the
/// LastChange `<Event>` as markup instead of escaping it), an unknown
/// entity, or a bare `&`.
pub(crate) fn decode_xml_text(raw: &str) -> String {
    let wrapped = format!("<v>{raw}</v>");
    let Ok(doc) = roxmltree::Document::parse(&wrapped) else {
        return raw.to_string();
    };
    let v = doc.root_element();
    if v.children().all(|n| n.is_text()) {
        // roxmltree merges adjacent text and CDATA into one text node.
        v.text().unwrap_or("").to_string()
    } else {
        raw.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_volume_change() {
        let body = r#"<?xml version="1.0"?>
<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0">
<e:property>
<LastChange>&lt;Event xmlns="urn:schemas-upnp-org:metadata-1-0/AVT_RCS"&gt;&lt;InstanceID val="0"&gt;&lt;Volume channel="Master" val="33"/&gt;&lt;Mute channel="Master" val="0"/&gt;&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange>
</e:property>
</e:propertyset>"#;
        let rc = parse_rendering_notify(body).expect("decode");
        assert_eq!(rc.volume, Some(33));
        assert_eq!(rc.mute, Some(false));
    }

    #[test]
    fn registry_matches_sid_and_publisher() {
        let reg = SubscriptionRegistry::new();
        let speaker: IpAddr = "192.168.1.50".parse().unwrap();
        let other: IpAddr = "192.168.1.99".parse().unwrap();
        assert_eq!(reg.check("uuid:a", speaker), NotifyAdmission::Unknown);

        let t = reg.begin_subscribe(vec![speaker]);
        assert_eq!(reg.check("uuid:a", speaker), NotifyAdmission::Pending);
        assert_eq!(reg.check("uuid:a", other), NotifyAdmission::Unknown);
        reg.finish_subscribe(t, Some(("uuid:a", std::time::Instant::now() + std::time::Duration::from_secs(60))));
        assert_eq!(reg.check("uuid:a", speaker), NotifyAdmission::Live);
        // IPv4-mapped form of the same address.
        assert_eq!(reg.check("uuid:a", "::ffff:192.168.1.50".parse().unwrap()), NotifyAdmission::Live);
        assert_eq!(reg.check("uuid:a", other), NotifyAdmission::Unknown);
        assert_eq!(reg.check("uuid:b", speaker), NotifyAdmission::Unknown);

        reg.remove("uuid:a");
        assert_eq!(reg.check("uuid:a", speaker), NotifyAdmission::Unknown);

        // A failed SUBSCRIBE leaves nothing behind.
        let t = reg.begin_subscribe(vec![speaker]);
        reg.finish_subscribe(t, None);
        assert_eq!(reg.check("uuid:a", speaker), NotifyAdmission::Unknown);
    }

    #[test]
    fn events_stop_at_the_negotiated_deadline() {
        let reg = SubscriptionRegistry::new();
        let peer = "192.0.2.1".parse().unwrap();
        let start = Instant::now();
        let until = start + Duration::from_secs(2);
        let token = reg.begin_subscribe(vec![peer]);
        reg.finish_subscribe(token, Some(("lease", until)));
        let at = |now| SubscriptionRegistry::check_locked(&reg.inner.lock().unwrap(), "lease", peer, now);
        assert_eq!(at(start), NotifyAdmission::Live);
        assert_eq!(at(until), NotifyAdmission::Unknown);
        reg.renew("lease", until + Duration::from_secs(1));
        assert_eq!(at(until), NotifyAdmission::Live);
        reg.remove("lease");
        reg.renew("lease", until);
        assert_eq!(at(start), NotifyAdmission::Unknown);
    }

    #[test]
    fn wait_live_sees_a_subscribe_that_completes_meanwhile() {
        let reg = Arc::new(SubscriptionRegistry::new());
        let speaker: IpAddr = "192.168.1.50".parse().unwrap();
        let t = reg.begin_subscribe(vec![speaker]);
        let r2 = reg.clone();
        let h = thread::spawn(move || r2.wait_live("uuid:late", speaker, Duration::from_secs(5)));
        thread::sleep(Duration::from_millis(50));
        reg.finish_subscribe(t, Some(("uuid:late", std::time::Instant::now() + std::time::Duration::from_secs(60))));
        assert!(h.join().unwrap());
        // Unknown publisher: no wait at all.
        let start = Instant::now();
        assert!(!reg.wait_live("uuid:late", "10.0.0.1".parse().unwrap(), Duration::from_secs(5)));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn publisher_addresses_from_event_url() {
        assert_eq!(
            publisher_addresses("http://192.168.1.50:1400/MediaRenderer/RenderingControl/Event"),
            vec!["192.168.1.50".parse::<IpAddr>().unwrap()]
        );
        assert!(publisher_addresses("not a url").is_empty());
    }

    #[test]
    fn unsubscribed_manager_does_not_resubscribe() {
        let m = GenaManager::new("http://127.0.0.1:1/gena".into());
        m.unsubscribe();
        assert!(m.subscribe("http://127.0.0.1:1/Event").is_err());
    }

    #[test]
    fn renewal_must_confirm_the_same_subscription() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        let fake = FakeRenderer::start(|_| Reply::raw(
            "HTTP/1.1 200 OK\r\nSID: uuid:other\r\nTIMEOUT: Second-90\r\nContent-Length: 0\r\n\r\n"
        ));
        let event_url = fake.url("/RenderingControl/Event");
        assert!(http_renew(&event_url, "uuid:first", 90).is_err());
        assert_eq!(http_renew(&event_url, "uuid:other", 90).unwrap(), 90);
        // An answer without the ID renews, for as long as the speaker says.
        let bare = FakeRenderer::start(|_| Reply::raw("HTTP/1.1 200 OK\r\nTIMEOUT: Second-20\r\nContent-Length: 0\r\n\r\n"));
        assert_eq!(http_renew(&bare.url("/RenderingControl/Event"), "uuid:first", 1800).unwrap(), 20);
    }

    #[test]
    fn a_short_grant_is_renewed_before_it_ends_and_never_in_a_tight_loop() {
        assert_eq!(granted(Some("Second-20"), 1800), 20);
        assert_eq!(granted(Some("Second-7200"), 1800), 1800, "never more than was asked for");
        assert_eq!(granted(Some("Second-infinite"), 1800), 1800);
        assert_eq!(granted(Some("Second-0"), 1800), 1);
        assert_eq!(granted(None, 1800), 1800);
        // Renewed at three quarters of the grant: before a speaker that
        // keeps to its 20 s stops sending.
        assert_eq!(renew_after(20), Duration::from_secs(15));
        assert_eq!(renew_after(1800), Duration::from_secs(1350));
        // A speaker that grants a second is asked every 5 s, and its events
        // are taken until then.
        assert_eq!(renew_after(1), Duration::from_secs(LEAST_RENEW_SECS));
        assert_eq!(admitted_for(1), Duration::from_secs(LEAST_RENEW_SECS));
        assert_eq!(admitted_for(20), Duration::from_secs(20));
        assert_eq!(renew_after(u64::MAX), Duration::from_millis(u64::MAX));
    }

    #[test]
    fn subscribe_completes_on_a_connection_the_renderer_leaves_open() {
        use crate::fake_renderer::{FakeRenderer, Reply};
        let fake = FakeRenderer::start(|_| {
            Reply::raw("HTTP/1.1 200 OK\r\nSID: uuid:held-open\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\n\r\n")
                .then_hold_open()
        });
        let m = GenaManager::new("http://127.0.0.1:1/gena".into());
        let start = Instant::now();
        assert_eq!(m.subscribe(&fake.url("/RenderingControl/Event")).unwrap(), "uuid:held-open");
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        let req = fake.next_request(Duration::from_secs(5)).unwrap();
        assert_eq!((req.method.as_str(), req.target.as_str()), ("SUBSCRIBE", "/RenderingControl/Event"));
        assert_eq!(req.header("CALLBACK"), Some("<http://127.0.0.1:1/gena>"));
        assert_eq!(req.header("NT"), Some("upnp:event"));
        assert_eq!(req.header("TIMEOUT"), Some("Second-1800"));
        registry().remove("uuid:held-open");
    }

    #[test]
    fn decode_xml_text_basic() {
        assert_eq!(
            decode_xml_text("a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos;"),
            "a & b <c> \"d\" 'e'"
        );
        // One level only: a double-escaped value keeps its inner escape
        // for the inner document's parser.
        assert_eq!(decode_xml_text("Tom &amp;amp; Jerry"), "Tom &amp; Jerry");
        assert_eq!(decode_xml_text(""), "");
    }

    #[test]
    fn decode_xml_text_keeps_non_ascii_text() {
        for name in ["Küche", "Salón", "Kök", "Séjour", "Emma’s Room", "Детская", "寝室", "🎵 Studio"] {
            assert_eq!(decode_xml_text(name), name);
            let escaped = format!("&lt;M ZoneName=&quot;{name}&quot;/&gt;");
            assert_eq!(decode_xml_text(&escaped), format!("<M ZoneName=\"{name}\"/>"));
        }
    }

    #[test]
    fn decode_xml_text_decodes_character_references_and_cdata() {
        assert_eq!(decode_xml_text("K&#252;che K&#xFC;che K&#xfc;che"), "Küche Küche Küche");
        assert_eq!(decode_xml_text("&#x1F3B5;"), "🎵");
        assert_eq!(decode_xml_text("&#60;Event/&#62;"), "<Event/>");
        assert_eq!(decode_xml_text("a<![CDATA[<Event a=\"1\"/>]]>b"), "a<Event a=\"1\"/>b");
    }

    #[test]
    fn decode_xml_text_leaves_what_is_not_character_data_alone() {
        // Child markup (an unescaped LastChange payload), an unknown entity,
        // a bare ampersand, a reference to a character XML forbids: as
        // written.
        for raw in [
            r#"<Event><Volume channel="Master" val="7"/></Event>"#,
            "a &nbsp; b",
            "fish & chips",
            "&#1;",
        ] {
            assert_eq!(decode_xml_text(raw), raw);
        }
    }

    #[test]
    fn parses_volume_change_with_non_ascii_text_alongside() {
        let body = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property>
<LastChange>&lt;Event xmlns="urn:schemas-upnp-org:metadata-1-0/RCS/"&gt;&lt;InstanceID val="0"&gt;&lt;PresetNameList val="Küche, Emma’s Room"/&gt;&lt;Volume channel="Master" val="21"/&gt;&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange>
</e:property></e:propertyset>"#;
        let rc = parse_rendering_notify(body).expect("decode");
        assert_eq!(rc.volume, Some(21));
    }

    #[test]
    fn parses_last_change_written_as_markup_or_cdata() {
        // Not escaped at all: read as markup.
        let body = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property>
<LastChange><Event xmlns="urn:schemas-upnp-org:metadata-1-0/RCS/"><InstanceID val="0"><Mute channel="Master" val="1"/></InstanceID></Event></LastChange>
</e:property></e:propertyset>"#;
        assert_eq!(parse_rendering_notify(body).expect("markup").mute, Some(true));
        // Wrapped in CDATA: read too.
        let body = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property>
<LastChange><![CDATA[<Event xmlns="urn:schemas-upnp-org:metadata-1-0/RCS/"><InstanceID val="0"><Volume channel="Master" val="9"/></InstanceID></Event>]]></LastChange>
</e:property></e:propertyset>"#;
        assert_eq!(parse_rendering_notify(body).expect("cdata").volume, Some(9));
    }

    #[test]
    fn parses_group_volume_change() {
        // GroupRenderingControl NOTIFY — flat properties, no LastChange.
        let body = r#"<?xml version="1.0"?>
<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0">
<e:property><GroupVolume>32</GroupVolume></e:property>
<e:property><GroupMute>1</GroupMute></e:property>
<e:property><GroupVolumeChangeable>1</GroupVolumeChangeable></e:property>
</e:propertyset>"#;
        let rc = parse_rendering_notify(body).expect("decode");
        assert_eq!(rc.volume, Some(32));
        assert_eq!(rc.mute, Some(true));
    }

    #[test]
    fn ignores_empty_group_notify() {
        let body = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0">
<e:property><GroupVolumeChangeable>1</GroupVolumeChangeable></e:property>
</e:propertyset>"#;
        assert!(parse_rendering_notify(body).is_none());
    }

    #[test]
    fn a_transport_notify_says_the_state_and_the_uri() {
        let body = r#"<?xml version="1.0"?>
<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>&lt;Event xmlns=&quot;urn:schemas-upnp-org:metadata-1-0/AVT/&quot;&gt;&lt;InstanceID val=&quot;0&quot;&gt;&lt;TransportState val=&quot;TRANSITIONING&quot;/&gt;&lt;AVTransportURI val=&quot;x-sonos-http:radio.mp3&quot;/&gt;&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange></e:property></e:propertyset>"#;
        assert_eq!(
            parse_transport_notify(body),
            Some(TransportChange {
                state: Some("TRANSITIONING".into()),
                uri: Some("x-sonos-http:radio.mp3".into()),
                title: None
            })
        );
        let volume_only = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>&lt;Event&gt;&lt;InstanceID val=&quot;0&quot;&gt;&lt;Volume channel=&quot;Master&quot; val=&quot;3&quot;/&gt;&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange></e:property></e:propertyset>"#;
        assert_eq!(parse_transport_notify(volume_only), None);
    }

    #[test]
    fn a_renewer_that_cant_start_leaves_the_session_going() {
        // A stack of 128 TiB can't be reserved: Windows and Linux refuse
        // the thread, as when either runs short of memory or threads.
        assert!(thread::Builder::new().stack_size(1 << 47).spawn(|| ()).is_err(), "this host makes such a thread");
        let gena = GenaManager::new("http://127.0.0.1:9/gena".into());
        assert!(gena.clone().spawn_renewer_on(thread::Builder::new().stack_size(1 << 47)).is_none());
        gena.unsubscribe();
    }

    #[test]
    fn an_unsubscribed_renewer_ends_at_once() {
        let gena = GenaManager::new("http://127.0.0.1:9/gena".into());
        let renewer = gena.clone().spawn_renewer_on(thread::Builder::new()).unwrap();
        let start = Instant::now();
        while !gena.waiting.load(Ordering::Acquire) {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::yield_now();
        }
        gena.unsubscribe();
        let started = Instant::now();
        while !renewer.is_finished() && started.elapsed() < Duration::from_secs(5) {
            std::thread::yield_now();
        }
        assert!(renewer.is_finished(), "the renewer thread outlived its subscription");
        renewer.join().unwrap();
    }
}
