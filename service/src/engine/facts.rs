//! What the app knows, as the model's facts.

use std::collections::HashMap;
use std::net::IpAddr;
use crate::app::App;
use crate::model::facts::*;
use crate::model::state::SpeakerId;
/// The addresses whose AirPlay entries the list leaves out: every room of
/// a Sonos group that `renderers` lists (its leading room and the others,
/// which have no row of their own), and every speaker bonded into a Sonos
/// room (a stereo pair's second speaker, a Sub, surrounds).
fn grouped_rooms(renderers: &[crate::ssdp::Renderer]) -> std::collections::HashSet<IpAddr> {
    let leaders = renderers
        .iter()
        .filter(|r| r.is_group())
        .flat_map(|r| std::iter::once(r.ip).chain(r.host_addrs.iter().copied()).chain(r.group_member_addrs.iter().copied()));
    let others = renderers.iter().flat_map(|r| r.hidden_devices.iter().map(|(ip, _)| *ip));
    leaders.chain(others).collect()
}

/// Every speaker the app knows, one entry per way of reaching it: a speaker
/// reached two ways is two entries that name each other as twins.
pub(crate) fn speaker_list(app: &App) -> Vec<SpeakerFacts> {
    let (settings, last) = {
        let uc = app.user_config.lock().unwrap();
        (uc.speaker_settings.clone(), uc.last_speaker_id.clone())
    };
    let row = |id: String, name: String, kind: SpeakerKind, address: String, presence: Presence| {
        let s = settings.get(&id);
        // *Show as*: the person's name for it, everywhere.
        let shown = s.and_then(|s| s.show_as.clone()).filter(|n| !n.trim().is_empty()).unwrap_or_else(|| name.clone());
        SpeakerFacts {
            used_here: s.is_some() || last.as_deref() == Some(id.as_str()),
            hidden: s.is_some_and(|s| s.hidden),
            advertises_password: false,
            id: SpeakerId::new(&id),
            name: shown,
            own_name: name,
            kind,
            address,
            presence,
            twin: None,
            last_used: s.and_then(|s| s.last_played),
        }
    };
    let mut out = Vec::new();
    let mut upnp_at: HashMap<IpAddr, usize> = HashMap::new();
    let mut upnp_id_at: HashMap<IpAddr, SpeakerId> = HashMap::new();
    let mut grouped = std::collections::HashSet::new();
    if let Some(d) = app.discovery.as_ref() {
        let renderers = d.renderers();
        grouped = grouped_rooms(&renderers);
        for r in renderers {
            *upnp_at.entry(r.ip).or_default() += 1;
            upnp_id_at.insert(r.ip, SpeakerId::new(&r.stable_id()));
            let kind = if r.is_group() {
                SpeakerKind::SonosGroup
            } else if r.is_sonos() && r.stereo_pair {
                SpeakerKind::SonosPair
            } else if r.is_sonos() {
                SpeakerKind::Sonos
            } else {
                SpeakerKind::Other { maker: None }
            };
            out.push(row(r.stable_id(), r.display_name(), kind, r.ip.to_string(), Presence::Found));
        }
    }
    let playing = app.session.lock().unwrap().as_ref().map(|s| s.stable_id());
    if let Some(d) = app.airplay_discovery.as_ref() {
        for r in d.renderers() {
            // A room of a Sonos group is reached as the group, by Sonos
            // only: by AirPlay this PC couldn't know which rooms sound.
            if grouped.contains(&r.ip) && playing.as_deref() != Some(r.stable_id().as_str()) {
                continue;
            }
            let usable = r.transport().is_some();
            let twin = twin_of(&r, &upnp_at, &upnp_id_at);
            let (kind, presence) = match &r.pair {
                Some(pair) if pair.is_complete() => (SpeakerKind::HomePodPair, Presence::Found),
                Some(pair) => {
                    let count = |n: usize| u8::try_from(n).unwrap_or(u8::MAX);
                    (SpeakerKind::HomePodPair, Presence::WaitingForPair { found: count(pair.members.len()), of: count(pair.expected) })
                }
                None if r.is_homepod() => (SpeakerKind::HomePod, Presence::Found),
                None if r.model.as_deref().is_some_and(|m| m.contains("AppleTV")) => {
                    (SpeakerKind::AppleTv, Presence::Found)
                }
                None => (SpeakerKind::AirPlay, Presence::Found),
            };
            // A pair that waits for a HomePod says so; anything else that
            // can't be played is one the app can't play to.
            let waiting = matches!(presence, Presence::WaitingForPair { .. });
            let presence = if usable || waiting { presence } else { Presence::CantPlay };
            let mut entry = row(r.stable_id(), r.friendly_name.clone(), kind, r.ip.to_string(), presence);
            entry.advertises_password = r.password_protected;
            if let Some(t) = twin {
                let airplay = entry.id.clone();
                if let Some(upnp) = out.iter_mut().find(|s| s.id == t) {
                    if matches!(upnp.kind, SpeakerKind::Other { .. })
                        && crate::delay::engine::airplay_family(&r) == crate::delay::Family::Sonos {
                        upnp.kind = SpeakerKind::Sonos;
                    }
                    upnp.twin = Some(airplay);
                    entry.twin = Some(t);
                }
            }
            out.push(entry);
        }
    }
    for s in app.sendspin_speakers(None) {
        if s.id == crate::sendspin_app::MA_OUTPUT_ID {
            continue;
        }
        let name = s.friendly_name.strip_suffix(" (Sendspin)").unwrap_or(&s.friendly_name).to_string();
        out.push(row(s.id, name, SpeakerKind::Sendspin, s.ip, Presence::Found));
    }
    for m in app.manual_speakers() {
        let kind = match m.kind {
            crate::manual_speakers::ManualKind::AirPlay => match app.find_airplay_renderer(&m.id()) {
                Some(r) if r.is_homepod() => SpeakerKind::HomePod,
                Some(r) if r.is_apple_tv() => SpeakerKind::AppleTv,
                _ => SpeakerKind::AirPlay,
            },
            crate::manual_speakers::ManualKind::Upnp => SpeakerKind::Other { maker: None },
        };
        out.push(row(m.id(), m.display_name(), kind, m.address_label(), Presence::Found));
    }
    out
}

/// The UPnP speaker that AirPlay receiver `r` is another way to: one UPnP
/// entry at the same address is the same speaker, which plays with less
/// delay. More than one, or a receiver claiming another's identity: unsure,
/// so separate rows. `upnp_at` counts the UPnP entries at each address,
/// `upnp_id_at` names one.
fn twin_of(
    r: &crate::airplay::AirPlayRenderer,
    upnp_at: &HashMap<IpAddr, usize>,
    upnp_id_at: &HashMap<IpAddr, SpeakerId>,
) -> Option<SpeakerId> {
    r.can_fold_with_upnp(upnp_at.get(&r.ip) == Some(&1))
        .then(|| upnp_id_at.get(&r.ip).cloned())
        .flatten()
}

/// The ids of the speaker `id` names, by each way of reaching it that the
/// list shows as one row: `id` first, then its twin (see [`speaker_list`]).
/// Asks only the searches, so it can be called with the session locked.
pub(crate) fn ways_of(app: &App, id: &str) -> Vec<String> {
    let mut ids = vec![id.to_owned()];
    let (Some(upnp), Some(airplay)) = (app.discovery.as_ref(), app.airplay_discovery.as_ref()) else { return ids };
    let mut upnp_at: HashMap<IpAddr, usize> = HashMap::new();
    let mut upnp_id_at: HashMap<IpAddr, SpeakerId> = HashMap::new();
    for r in upnp.renderers() {
        *upnp_at.entry(r.ip).or_default() += 1;
        upnp_id_at.insert(r.ip, SpeakerId::new(&r.stable_id()));
    }
    for r in airplay.renderers() {
        let Some(twin) = twin_of(&r, &upnp_at, &upnp_id_at) else { continue };
        let own = r.stable_id();
        let other = if twin.as_str() == id { own } else if own == id { twin.as_str().to_owned() } else { continue };
        if !ids.contains(&other) {
            ids.push(other);
        }
    }
    ids
}

/// Each Sonos room that plays as part of another room's group in the list,
/// with the name of the room that leads its group.
pub(crate) fn grouped_members(app: &App) -> HashMap<SpeakerId, String> {
    let Some(d) = app.discovery.as_ref() else { return HashMap::new() };
    d.renderers()
        .into_iter()
        .filter(|r| r.is_group())
        .flat_map(|r| {
            let leader = r.room_name().to_owned();
            r.group_member_ids.into_iter().map(move |id| (SpeakerId::new(&id), leader.clone()))
        })
        .collect()
}

/// The adjustments offered for this way of playing on a speaker.
pub(crate) fn delay_range(d: &crate::delay::DelayStatus) -> Option<(DelayRange, Applies)> {
    use crate::delay::{Applies as A, Unchangeable as U};
    let applies = match d.applies {
        Ok(A::Live) => Applies::Live,
        Ok(A::Reconnect) => Applies::Reconnect,
        Err(U::KeptBySpeakerOnSteady) => Applies::Fixed,
        Err(U::NoSpeaker | U::MusicAssistant) => return None,
    };
    let range = d
        .limits
        .map(|l| DelayRange { max_removed_ms: l.remove_ms, max_added_ms: l.add_ms })
        .unwrap_or(DelayRange { max_removed_ms: 0, max_added_ms: 0 });
    Some((range, applies))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::airplay::{discovery::RAOP_SERVICE, AirPlayDiscoveryState};
    use crate::discovery_net::LanTargets;
    use crate::ssdp::{DiscoveryState, Renderer};
    use std::sync::Arc;

    /// Living Room leads a group with Kitchen; Den plays on its own. Each
    /// room also announces itself by AirPlay.
    fn household() -> Arc<App> {
        let mut leader = Renderer::sonos_for_tests("uuid:RINCON_L", "Living Room", "192.168.1.20");
        leader.group_members = vec!["Kitchen".into()];
        leader.group_member_ids = vec!["uuid:RINCON_K".into()];
        leader.hidden_devices = vec![("192.168.1.21".parse().unwrap(), "Kitchen".into())];
        let upnp = DiscoveryState::new();
        upnp.replace(vec![leader, Renderer::sonos_for_tests("uuid:RINCON_D", "Den", "192.168.1.30")]);
        let airplay = AirPlayDiscoveryState::with_lan(LanTargets::from_networks([("192.168.1.10".parse().unwrap(), 24)]));
        for (mac, name, ip) in [("0A0000000020", "Living Room", "192.168.1.20"), ("0A0000000021", "Kitchen", "192.168.1.21"), ("0A0000000030", "Den", "192.168.1.30")] {
            let info = mdns_sd::ServiceInfo::new(RAOP_SERVICE, &format!("{mac}@{name}"), "sonos.local.", ip, 7000, &[("et", "0,1"), ("cn", "0,1")][..])
                .unwrap();
            airplay.ingest_for_tests(RAOP_SERVICE, &info);
        }
        App::with_settings(App::test_config(), crate::user_config::UserConfig::in_memory(), Some(upnp), Some(Arc::new(airplay)))
    }

    /// A room that plays as part of a Sonos group has no row of its own,
    /// not even by AirPlay: the group's row reaches it. A room on its own
    /// keeps its AirPlay way, as the twin of its Sonos row.
    #[test]
    fn rooms_of_a_sonos_group_have_no_airplay_rows() {
        let rows: Vec<(String, String, Option<String>)> = speaker_list(&household())
            .into_iter()
            .map(|s| (s.id.as_str().to_string(), s.name, s.twin.map(|t| t.as_str().to_string())))
            .collect();
        let row = |id: &str, name: &str, twin: Option<&str>| (id.to_string(), name.to_string(), twin.map(str::to_string));
        assert_eq!(
            rows,
            [
                row("uuid:RINCON_L", "Living Room + Kitchen", None),
                row("uuid:RINCON_D", "Den", Some("airplay:0A0000000030")),
                row("airplay:0A0000000030", "Den", Some("uuid:RINCON_D")),
            ]
        );
    }
}
