//! Windows' side of the seam: Core Audio for Windows' outputs, their
//! names, levels and meters and which apps play on them; `IPolicyConfig`
//! to switch the default output (as Sound settings does); a hidden window
//! that hears sleep, wake, sign-out and shutdown; and the hand-back that
//! runs when the app ends without quitting.
//!
//! One worker thread watches Core Audio outputs and sessions. It looks at Windows
//! every quarter second, keeps what it saw for the engine to read without
//! waiting, and tells the engine when the default output or the set of
//! outputs changed. Switching and setting a level go to the worker and wait for it
//! (at most two seconds), so a hung audio service never holds the engine
//! for long. A change the worker hasn't started by then is never made, and
//! one Windows finishes late doesn't stand against what was asked since
//! ([`super::writes`]).

#![cfg(windows)]

mod desk;
mod endpoint_refresh;
mod hotkeys;
pub(crate) use hotkeys::windows_key_down;
mod install;
pub(crate) use install::running_install_dir;
mod network;
mod pnp;
pub(crate) use pnp::topology_handles;
mod pass;
mod players;
mod repair;
pub use repair::{reinstall_driver_elevated, repair_output};

/// Whether this copy can install its sound driver again: the files that
/// takes are beside it.
pub(super) fn can_reinstall_driver() -> bool {
    install::available_app(install::REINSTALL_FILES).is_ok()
}

pub(super) fn reinstall_driver(approved: &mut dyn FnMut()) -> super::Reinstall {
    repair::reinstall(approved)
}

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError, Sender};
use log::{debug, info, warn};
use windows::core::{Interface, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_DeviceInterface_FriendlyName, PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName,
};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    eCommunications, eConsole, eMultimedia, eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED, PKEY_AudioEndpoint_FormFactor,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PROPERTYKEY};

use super::writes::{self, Call, Change};
use super::{
    AppAudio, AudioSessions, EventSink, Handback, OurDevice, OutputInfo, OutputKind, Outputs, PcOutputId, Platform,
    Role, SystemEvent, SystemEvents,
};

/// How often the worker looks at Windows.
const LOOK_EVERY: Duration = Duration::from_millis(250);
/// The longest a switch or a level change waits for the worker.
const WAIT_FOR_WORKER: Duration = Duration::from_secs(2);

/// The workers and subscriptions belong to this Windows process.
pub(crate) fn platform() -> Platform {
    static PLATFORM: OnceLock<Platform> = OnceLock::new();
    PLATFORM
        .get_or_init(|| {
            let mut p = Platform::passive();
            p.ending = output_ending().clone();
            let audio = Shared::start();
            p.device = Arc::new(WindowsDevice(audio.clone()));
            if let Some(shared) = audio {
                crate::endpoint_name::platform_names_the_device();
                let w = Arc::new(Windows(shared));
                install_crash_handback(&*w);
                start_session_window();
                p.outputs = w.clone();
                p.sessions = w.clone();
                p.handback = w;
            } else {
                warn!("Windows' sound outputs can't be read here; the person chooses the output in Windows");
            }
            p.events = notices().clone();
            p.hotkeys = Arc::new(hotkeys::WindowsKeys);
            p.players = players::players().clone();
            p.network = network::start();
            p.pass = Arc::new(pass::WindowsPass::new(p.outputs.clone()));
            p.desk = Arc::new(desk::WindowsDesk::default());
            p
        })
        .clone()
}

#[derive(Default)]
struct Notices(Mutex<Vec<EventSink>>);

fn notices() -> &'static Arc<Notices> {
    static NOTICES: OnceLock<Arc<Notices>> = OnceLock::new();
    NOTICES.get_or_init(Arc::default)
}

impl Notices {
    fn tell(&self, event: SystemEvent) {
        let sinks = self.0.lock().unwrap().clone();
        // The app's builds abort at a panic, so there is nothing to catch
        // here: a subscriber only sends on a channel.
        for sink in sinks {
            sink(event.clone());
        }
    }
}

impl SystemEvents for Notices {
    fn subscribe(&self, sink: EventSink) {
        self.0.lock().unwrap().push(sink);
    }
}

/// Initialises WinRT and COM on a worker. The guard stays on that thread
/// and is dropped after its last interface.
struct Apartment(std::marker::PhantomData<std::rc::Rc<()>>);

impl Apartment {
    fn enter() -> windows::core::Result<Self> {
        use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
        // SAFETY: a new worker enters its MTA and balances success in Drop.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: this guard owns one successful RoInitialize on this thread.
        unsafe { windows::Win32::System::WinRT::RoUninitialize() };
    }
}

/// Walk a process snapshot until the visitor finds its process.
fn find_process(mut visit: impl FnMut(u32, &str) -> bool) -> bool {
    use windows::core::Owned;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    // SAFETY: the snapshot's sole handle belongs to Owned. Each successful
    // call fills the sized entry, whose inline name is read within its bounds.
    unsafe {
        let Ok(handle) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let snapshot = Owned::new(handle);
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut next = Process32FirstW(*snapshot, &mut entry);
        while next.is_ok() {
            let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            if visit(entry.th32ProcessID, &String::from_utf16_lossy(&entry.szExeFile[..end])) {
                return true;
            }
            next = Process32NextW(*snapshot, &mut entry);
        }
        false
    }
}

/// See [`super::tcp_port_holder`].
pub(super) fn tcp_port_holder(port: u16) -> Option<String> {
    let pid = tcp_listener_pid(port)?;
    let mut name = None;
    find_process(|id, exe| {
        if id == pid {
            name = Some(exe.to_string());
        }
        id == pid
    });
    Some(match name {
        Some(exe) => format!("{exe} (process {pid})"),
        None => format!("process {pid}"),
    })
}

/// The process listening on TCP `port`, IPv4 or IPv6, as Windows' tables
/// of listening sockets say.
fn tcp_listener_pid(port: u16) -> Option<u32> {
    use windows::Win32::NetworkManagement::IpHelper::{MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER};
    use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    // The tables give a port in network byte order, in the low 16 bits.
    let wanted = u32::from(port.to_be());
    let v4 = tcp_table(u32::from(AF_INET.0), TCP_TABLE_OWNER_PID_LISTENER).and_then(|table| {
        table_rows::<MIB_TCPROW_OWNER_PID>(&table).find(|r| r.dwLocalPort == wanted).map(|r| r.dwOwningPid)
    });
    v4.or_else(|| {
        tcp_table(u32::from(AF_INET6.0), TCP_TABLE_OWNER_PID_LISTENER).and_then(|table| {
            table_rows::<MIB_TCP6ROW_OWNER_PID>(&table).find(|r| r.dwLocalPort == wanted).map(|r| r.dwOwningPid)
        })
    })
}

/// Whether a program listens on TCP `port`, and whether connections on it
/// hold it (closing ones among them: Windows keeps those a few minutes).
fn tcp_port_use(port: u16) -> (bool, bool) {
    use windows::Win32::NetworkManagement::IpHelper::{
        MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, MIB_TCP_STATE_LISTEN, TCP_TABLE_OWNER_PID_ALL,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    let wanted = u32::from(port.to_be());
    let mut states = Vec::new();
    if let Some(table) = tcp_table(u32::from(AF_INET.0), TCP_TABLE_OWNER_PID_ALL) {
        states.extend(table_rows::<MIB_TCPROW_OWNER_PID>(&table).filter(|r| r.dwLocalPort == wanted).map(|r| r.dwState));
    }
    if let Some(table) = tcp_table(u32::from(AF_INET6.0), TCP_TABLE_OWNER_PID_ALL) {
        states.extend(table_rows::<MIB_TCP6ROW_OWNER_PID>(&table).filter(|r| r.dwLocalPort == wanted).map(|r| r.dwState));
    }
    let listen = MIB_TCP_STATE_LISTEN.0 as u32;
    (states.contains(&listen), states.iter().any(|&s| s != listen))
}

/// See [`super::bind_tcp_listener`].
pub(super) fn bind_exclusive(addr: std::net::SocketAddr) -> std::io::Result<std::net::TcpListener> {
    match bind_listener(addr, true) {
        Err(e) if addr.port() != 0 && {
            let (listened, closing) = tcp_port_use(addr.port());
            super::share_port_after(e.kind(), listened, closing)
        } =>
        {
            warn!(
                "port {} is held only by connections that are closing (the app's last run, most likely); \
                 listening on it without keeping other programs off it",
                addr.port()
            );
            bind_listener(addr, false)
        }
        other => other,
    }
}

/// A listening TCP socket on `addr`, the port's only one when `exclusive`.
fn bind_listener(addr: std::net::SocketAddr, exclusive: bool) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{setsockopt, WSAGetLastError, SOCKET, SOL_SOCKET, SO_EXCLUSIVEADDRUSE};
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if exclusive {
        // SAFETY: an open socket; the option takes a BOOL, given as four
        // bytes that outlive the call.
        let rc = unsafe {
            setsockopt(SOCKET(socket.as_raw_socket() as usize), SOL_SOCKET, SO_EXCLUSIVEADDRUSE, Some(&1i32.to_ne_bytes()))
        };
        if rc != 0 {
            // SAFETY: reads this thread's last socket error.
            return Err(std::io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0));
        }
    }
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    Ok(socket.into())
}

/// Windows' table of TCP sockets of address family `family` in the form
/// `class` asks for, with each one's process: a count, then the rows.
fn tcp_table(family: u32, class: windows::Win32::NetworkManagement::IpHelper::TCP_TABLE_CLASS) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{BOOL, ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::GetExtendedTcpTable;
    let mut size = 0u32;
    // The table can grow between asking its size and reading it.
    for _ in 0..3 {
        let mut table = vec![0u8; size as usize];
        let buffer = (!table.is_empty()).then(|| table.as_mut_ptr().cast());
        // SAFETY: `size` is the byte length of `table`; Windows fills it, or
        // leaves it alone and says the size it needs.
        let rc = unsafe { GetExtendedTcpTable(buffer, &mut size, BOOL(0), family, class, 0) };
        if rc == NO_ERROR.0 && !table.is_empty() {
            return Some(table);
        }
        if rc != ERROR_INSUFFICIENT_BUFFER.0 {
            return None;
        }
    }
    None
}

/// The rows of a table Windows wrote: a `u32` count, then that many rows
/// of `T` (aligned to 4 bytes, so they start right after the count), each
/// read where it lies.
fn table_rows<T: Copy>(table: &[u8]) -> impl Iterator<Item = T> + '_ {
    let count = table.get(..4).map_or(0, |b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as usize);
    table.get(4..).unwrap_or_default().chunks_exact(size_of::<T>()).take(count).map(|row| {
        // SAFETY: `row` is `size_of::<T>()` bytes Windows wrote as a `T`, a
        // plain struct of integers, read without assuming its alignment.
        unsafe { row.as_ptr().cast::<T>().read_unaligned() }
    })
}

/// What the worker last saw.
#[derive(Clone, Default)]
struct Seen {
    default: Option<PcOutputId>,
    multimedia: Option<PcOutputId>,
    calls: Option<PcOutputId>,
    ours: Option<PcOutputId>,
    disabled_ours: Option<PcOutputId>,
    outputs: Vec<OutputInfo>,
    levels: HashMap<PcOutputId, (u8, bool)>,
    peaks: HashMap<PcOutputId, f32>,
    sessions: Vec<AppAudio>,
}

enum Job {
    CaptureName(PcOutputId, Sender<Option<String>>),
    /// A change of Windows' audio settings: a default output, a level, a
    /// mute, or the app's output switched on again.
    Write(Arc<writes::Write>),
}

struct Shared {
    seen: Mutex<Seen>,
    jobs: OnceLock<Sender<Job>>,
    /// What was asked of each setting last.
    asked: Mutex<writes::Asked>,
}

impl Shared {
    /// Keep looking for Core Audio if it was unavailable at startup.
    fn start() -> Option<Arc<Shared>> {
        let shared = Arc::new(Shared { seen: Mutex::new(Seen::default()), jobs: OnceLock::new(), asked: Mutex::default() });
        let (ready_tx, ready) = bounded(1);
        let for_worker = shared.clone();
        std::thread::Builder::new().name("stream-to-speaker-windows-audio".into()).spawn(move || {
            let open = || -> windows::core::Result<_> {
                let apartment = Apartment::enter()?;
                // SAFETY: the worker owns the apartment and will drop its enumerator before leaving it.
                let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
                Ok((apartment, enumerator))
            };
            let mut first = Some(ready_tx);
            let (_apartment, enumerator) = loop {
                match open() {
                    Ok(audio) => break audio,
                    Err(e) => {
                        if let Some(first) = first.take() {
                            warn!("Core Audio is unavailable, retrying: {e}");
                            let _ = first.send(());
                        }
                        std::thread::sleep(WAIT_FOR_WORKER);
                    }
                }
            };
            let mut worker = Worker { enumerator, endpoints: HashMap::new(), apps: HashMap::new() };
            worker.look(&for_worker);
            let (jobs, rx) = unbounded();
            let _ = for_worker.jobs.set(jobs);
            if let Some(first) = first { let _ = first.send(()); }
            worker.run(&rx, &for_worker);
        }).ok()?;
        let _ = ready.recv_timeout(WAIT_FOR_WORKER);
        Some(shared)
    }

    /// Have the worker make `changes` and wait for Windows' answer, so long
    /// at most. Without one in time the write is given up: it never runs if
    /// the worker hasn't started it, and if Windows has it, what it does
    /// late is put right by the worker ([`writes::carry_out`]).
    fn write(&self, changes: Vec<Change>) -> Result<(), String> {
        let jobs = self.jobs.get().ok_or("Windows audio is still starting")?;
        let write = self.asked.lock().unwrap().ask(changes);
        jobs.send(Job::Write(write.clone())).map_err(|_| "the Windows audio worker has stopped".to_string())?;
        match write.wait(WAIT_FOR_WORKER) {
            writes::Outcome::Known(result) => result,
            writes::Outcome::Cancelled | writes::Outcome::StillInWindows => Err("Windows didn't answer in time".into()),
        }
    }
}

/// The Core Audio objects of one active output, kept while it stays and
/// opened again as [`endpoint_refresh::reopen_due`] says.
struct Endpoint {
    ours: bool,
    info: OutputInfo,
    volume: Option<IAudioEndpointVolume>,
    meter: Option<IAudioMeterInformation>,
    sessions: Option<IAudioSessionManager2>,
    /// When they were opened, or last tried again.
    opened: Instant,
    /// A call on one of them failed since.
    failed: bool,
}

impl Endpoint {
    /// Windows didn't make one of them.
    fn missing(&self) -> bool {
        self.volume.is_none() || self.meter.is_none() || self.sessions.is_none()
    }
}

struct Worker {
    enumerator: IMMDeviceEnumerator,
    endpoints: HashMap<PcOutputId, Endpoint>,
    /// Process id → the app's name.
    /// Each process's name and key, read once.
    apps: HashMap<u32, (String, String)>,
}

impl Worker {
    fn run(&mut self, rx: &Receiver<Job>, shared: &Shared) {
        loop {
            match rx.recv_timeout(LOOK_EVERY) {
                Ok(Job::Write(write)) => writes::carry_out(&write, &shared.asked, &mut Turn { worker: &mut *self, shared }),
                Ok(Job::CaptureName(id, reply)) => {
                    // SAFETY: this worker owns the enumerator and reads the live endpoint's property store.
                    let name = unsafe {
                        self.enumerator.GetDevice(&windows::core::HSTRING::from(id.as_str())).ok()
                            .and_then(|device| device.OpenPropertyStore(STGM_READ).ok())
                            .and_then(|store| text_of(&store, &PKEY_Device_FriendlyName))
                    };
                    let _ = reply.send(name);
                }
                Err(RecvTimeoutError::Timeout) => self.look(shared),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Look at Windows and keep what was seen.
    fn look(&mut self, shared: &Shared) {
        let mut seen = shared.seen.lock().unwrap().clone();
        seen.ours = None;
        seen.outputs.clear();
        // SAFETY: calls on Core Audio objects this thread created.
        unsafe {
            // An enumerator that can't list the outputs any more is made
            // again (Windows' audio services restarted under it).
            let mut active = self.render_ids(DEVICE_STATE_ACTIVE);
            if !active.complete && active.items.is_empty() {
                self.renew_enumerator();
                active = self.render_ids(DEVICE_STATE_ACTIVE);
            }
            active.remove_absent(&mut self.endpoints);
            let default = |role, previous: Option<PcOutputId>| {
                let known = previous.filter(|id| !active.complete || active.items.contains_key(id));
                match self.enumerator.GetDefaultAudioEndpoint(eRender, role) {
                    Ok(device) => device_id(&device).or(known),
                    Err(e) if e.code() == windows::Win32::Foundation::ERROR_NOT_FOUND.to_hresult() => None,
                    Err(_) => known,
                }
            };
            seen.default = default(eConsole, seen.default);
            seen.multimedia = default(eMultimedia, seen.multimedia);
            seen.calls = default(eCommunications, seen.calls);
            let looking_for_ours = !active.items.keys().any(|id| self.endpoints.get(id).is_some_and(|e| e.ours));
            let now = Instant::now();
            for (id, device) in &active.items {
                let kept = self
                    .endpoints
                    .get_mut(id)
                    .filter(|e| !endpoint_refresh::reopen_due(e.opened, now, e.failed, e.missing()));
                if let Some(endpoint) = kept {
                    // The PnP parent can appear after Core Audio first lists the endpoint.
                    if looking_for_ours {
                        if let Some(info) = endpoint_info(id, device) { endpoint.info = info; }
                        endpoint.ours = is_ours(&endpoint.info).unwrap_or(endpoint.ours);
                    }
                    if endpoint.ours && endpoint.volume.is_none() {
                        endpoint.volume = device.Activate(CLSCTX_ALL, None).ok();
                    }
                    continue;
                }
                let known_ours = self.endpoints.get(id).is_some_and(|e| e.ours);
                match open_endpoint(id, device, known_ours) {
                    Some(endpoint) => {
                        self.endpoints.insert(id.clone(), endpoint);
                    }
                    // Listed but not described this time: what was kept
                    // stays until the next try.
                    None => {
                        if let Some(e) = self.endpoints.get_mut(id) {
                            e.opened = now;
                            e.failed = false;
                        }
                    }
                }
            }
            // A disabled endpoint can be positively identified even when the
            // active list could not confirm that it left.
            seen.ours = active.items.keys().find(|id| self.endpoints.get(*id).is_some_and(|e| e.ours)).cloned();
            seen.disabled_ours = if seen.ours.is_some() { None } else {
                self.disabled_output(seen.disabled_ours.take().filter(|id| !active.items.contains_key(id)))
            };
            if let Some(disabled) = &seen.disabled_ours {
                if !active.items.contains_key(disabled) { self.endpoints.remove(disabled); }
            }
            // Keep the last readings only for endpoints this partial list
            // could neither identify nor remove. Sample the readable ones anew.
            let unread = |id: &PcOutputId| !active.items.contains_key(id) && self.endpoints.contains_key(id);
            seen.levels.retain(|id, _| unread(id));
            seen.peaks.retain(|id, _| unread(id));
            seen.sessions.retain(|s| unread(&s.output));
            for (id, e) in self.endpoints.iter_mut() {
                seen.outputs.push(e.info.clone());
                if e.ours && seen.ours.is_none() && seen.disabled_ours.is_none() {
                    seen.ours = Some(id.clone());
                }
                if !active.items.contains_key(id) { continue; }
                if let Some(v) = &e.volume {
                    let muted = v.GetMute();
                    let level = if e.ours {
                        v.GetMasterVolumeLevel()
                            .map(|db| crate::volume_sync::millibels_to_sonos((db * 100.0).round() as i32) as u8)
                    } else {
                        v.GetMasterVolumeLevelScalar().map(|s| (s * 100.0).round().clamp(0.0, 100.0) as u8)
                    };
                    e.failed |= muted.is_err() || level.is_err();
                    let muted = muted.map(|b| b.as_bool()).unwrap_or(false);
                    if let Ok(level) = level {
                        seen.levels.insert(id.clone(), (level, muted));
                    }
                }
                if let Some(m) = &e.meter {
                    let peak = m.GetPeakValue();
                    e.failed |= peak.is_err();
                    seen.peaks.insert(id.clone(), peak.unwrap_or(0.0));
                }
            }
            let managers: Vec<_> = active.items.keys().filter_map(|id| {
                Some((id.clone(), self.endpoints.get(id)?.sessions.clone()?))
            }).collect();
            for (id, manager) in &managers {
                if !self.sessions_on(id, manager, &mut seen.sessions) {
                    if let Some(e) = self.endpoints.get_mut(id) { e.failed = true; }
                }
            }
        }
        seen.outputs.sort_by(|a, b| a.friendly.to_lowercase().cmp(&b.friendly.to_lowercase()));
        let (default_changed, outputs_changed) = {
            let mut was = shared.seen.lock().unwrap();
            let ids = |s: &Seen| s.outputs.iter().map(|o| o.id.clone()).collect::<Vec<_>>();
            let changes = (was.default != seen.default || was.multimedia != seen.multimedia, was.ours != seen.ours || was.disabled_ours != seen.disabled_ours || ids(&was) != ids(&seen));
            let first = was.outputs.is_empty() && was.default.is_none();
            *was = seen;
            if first {
                (false, false)
            } else {
                changes
            }
        };
        if outputs_changed {
            notices().tell(SystemEvent::OutputsChanged);
        }
        if default_changed {
            notices().tell(SystemEvent::DefaultOutputChanged);
        }
    }

    fn disabled_output(&self, previous: Option<PcOutputId>) -> Option<PcOutputId> {
        // SAFETY: only the audio worker uses its enumerator.
        unsafe { self.render_ids(DEVICE_STATE_DISABLED) }.identified(previous, |id| {
            pnp::endpoint_parent(id.as_str()).ok().map(|parent| parent.is_some())
        })
    }

    /// # Safety
    /// On this worker's thread only.
    unsafe fn render_ids(&self, state: DEVICE_STATE) -> endpoint_refresh::Inventory<PcOutputId, IMMDevice> {
        let all = self.enumerator.EnumAudioEndpoints(eRender, state).ok();
        let count = all.as_ref().and_then(|list| list.GetCount().ok());
        endpoint_refresh::Inventory::read(count, |i| {
            let device = all.as_ref()?.Item(i).ok()?;
            Some((device_id(&device)?, device))
        })
    }

    /// A new enumerator in place of one that can't list the outputs; the
    /// old one stays when Windows can't make one either.
    fn renew_enumerator(&mut self) {
        // SAFETY: made on this worker's thread, which is in its apartment.
        match unsafe { CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(fresh) => {
                info!("Windows audio: the list of outputs couldn't be read; asking Windows again");
                self.enumerator = fresh;
            }
            Err(e) => debug!("Windows audio: no new enumerator yet: {e}"),
        }
    }

    /// Open `id`'s Core Audio objects again now; whether that worked.
    fn reopen(&mut self, id: &PcOutputId) -> bool {
        // SAFETY: the enumerator and the device belong to this worker's thread.
        let known_ours = self.endpoints.get(id).is_some_and(|e| e.ours);
        let fresh = unsafe {
            self.enumerator
                .GetDevice(&windows::core::HSTRING::from(id.as_str()))
                .ok()
                .and_then(|device| open_endpoint(id, &device, known_ours))
        };
        match fresh {
            Some(endpoint) => {
                self.endpoints.insert(id.clone(), endpoint);
                true
            }
            None => false,
        }
    }

    /// The apps that have an active session on `id`, with their peaks;
    /// whether the session list could be read.
    ///
    /// # Safety
    /// On this worker's thread only.
    unsafe fn sessions_on(&mut self, id: &PcOutputId, manager: &IAudioSessionManager2, out: &mut Vec<AppAudio>) -> bool {
        let Ok(list) = manager.GetSessionEnumerator() else { return false };
        let Ok(count) = list.GetCount() else { return false };
        for i in 0..count {
            let Ok(session) = list.GetSession(i) else { continue };
            if session.GetState().map(|s| s != AudioSessionStateActive).unwrap_or(true) {
                continue;
            }
            let Ok(control) = session.cast::<IAudioSessionControl2>() else { continue };
            let system_sounds = control.IsSystemSoundsSession().0 == 0;
            let pid = control.GetProcessId().unwrap_or(0);
            let peak = session.cast::<IAudioMeterInformation>().ok().and_then(|m| m.GetPeakValue().ok()).unwrap_or(0.0);
            let (app, key) = if system_sounds {
                ("System".to_string(), String::new())
            } else {
                self.apps.entry(pid).or_insert_with(|| app_name_and_key(pid)).clone()
            };
            out.push(AppAudio { app, key, output: id.clone(), peak, system_sounds });
        }
        true
    }

    /// Write an output's level, its mute, or both: what isn't given isn't
    /// written, so Windows keeps what it has.
    fn set_volume(&self, id: &PcOutputId, level: Option<u8>, muted: Option<bool>) -> Result<(), String> {
        let e = self.endpoints.get(id).ok_or("no such output")?;
        let v = e.volume.as_ref().ok_or("its level can't be set")?;
        // SAFETY: calls on an endpoint volume this thread activated.
        unsafe {
            if let Some(level) = level.map(|level| level.min(100)) {
                if e.ours {
                    // The app's own output: in dB, on the linear mapping its
                    // level node uses (Windows draws that node's slider
                    // linearly, so the scalar call's taper would misplace it).
                    let db = crate::volume_sync::sonos_to_millibels(level as u32) as f32 / 100.0;
                    v.SetMasterVolumeLevel(db, std::ptr::null()).map_err(|e| e.to_string())?;
                } else {
                    v.SetMasterVolumeLevelScalar(level as f32 / 100.0, std::ptr::null()).map_err(|e| e.to_string())?;
                }
            }
            if let Some(muted) = muted {
                v.SetMute(windows::Win32::Foundation::BOOL::from(muted), std::ptr::null()).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// One call into Windows for a write.
    fn call(&mut self, call: Call, shared: &Shared) -> Result<(), String> {
        match call {
            Call::Defaults(id, roles) => output_ending().change(|| set_default(&id, &roles)),
            Call::Volume(id, level, muted) => {
                let r = self.set_volume(&id, level, muted);
                // Its volume object may be one Windows' audio service
                // dropped when it restarted: once more on a new one.
                if r.is_err() && self.reopen(&id) {
                    return self.set_volume(&id, level, muted);
                }
                r
            }
            Call::TurnOn => {
                let previous = shared.seen.lock().unwrap().disabled_ours.clone();
                let disabled = self.disabled_output(previous);
                disabled.ok_or_else(|| "No disabled Stream To Speaker endpoint".to_string())
                    .and_then(|id| crate::endpoint_name::turn_on_endpoint(id.as_str()).map_err(|e| e.to_string()))
            }
        }
    }
}

/// The worker's turn for one write.
struct Turn<'a> {
    worker: &'a mut Worker,
    shared: &'a Shared,
}

impl writes::Carrier for Turn<'_> {
    fn write(&mut self, changes: &[Change]) -> Result<(), String> {
        // Every call is made; the first refusal is the answer.
        let mut result = Ok(());
        for call in writes::calls(changes) {
            let made = self.worker.call(call, self.shared);
            if result.is_ok() {
                result = made;
            }
        }
        result
    }

    fn look(&mut self) {
        self.worker.look(self.shared);
    }
}

fn read_device_id(device: &IMMDevice) -> anyhow::Result<String> {
    // SAFETY: GetId returns a terminated string allocated by COM. Copy it before freeing it.
    unsafe {
        let id: PWSTR = device.GetId().context("Read render endpoint ID")?;
        anyhow::ensure!(!id.is_null(), "Windows returned a null render endpoint ID");
        let text = id.to_string();
        CoTaskMemFree(Some(id.0 as *const _));
        text.context("Decode render endpoint ID")
    }
}

fn device_id(device: &IMMDevice) -> Option<PcOutputId> {
    read_device_id(device).ok().map(|id| PcOutputId::new(&id))
}

/// A string property, if set.
///
/// # Safety
/// `store` must be a live property store.
unsafe fn text_of(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    let value = store.GetValue(key).ok()?;
    let text = value.to_string();
    (!text.is_empty()).then_some(text)
}

/// Read an output's names and form factor from its property store.
///
/// # Safety
/// `device` must be a live IMMDevice on this thread.
unsafe fn endpoint_info(id: &PcOutputId, device: &IMMDevice) -> Option<OutputInfo> {
    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let friendly = text_of(&store, &PKEY_Device_FriendlyName).unwrap_or_default();
    let name = text_of(&store, &PKEY_Device_DeviceDesc).unwrap_or_else(|| friendly.clone());
    let device_name = text_of(&store, &PKEY_DeviceInterface_FriendlyName).unwrap_or_default();
    let form = store.GetValue(&PKEY_AudioEndpoint_FormFactor).ok().and_then(|v| u32::try_from(&v).ok());
    let kind = match form {
        // Speakers.
        Some(1) => OutputKind::Speakers,
        // Headphones, a headset.
        Some(3) | Some(5) => OutputKind::Headphones,
        // A display over HDMI or DisplayPort.
        Some(9) => OutputKind::Display,
        _ => OutputKind::Other,
    };
    Some(OutputInfo { id: id.clone(), friendly, name, device: device_name, kind })
}

/// Activate the objects used to monitor this output.
///
/// # Safety
/// `device` must be a live IMMDevice on this thread.
unsafe fn open_endpoint(id: &PcOutputId, device: &IMMDevice, known_ours: bool) -> Option<Endpoint> {
    let info = endpoint_info(id, device)?;
    Some(Endpoint {
        ours: is_ours(&info).unwrap_or(known_ours),
        volume: device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok(),
        meter: device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok(),
        sessions: device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None).ok(),
        info,
        opened: Instant::now(),
        failed: false,
    })
}

fn is_ours(info: &OutputInfo) -> Option<bool> {
    pnp::endpoint_parent(info.id.as_str()).ok().map(|p| p.is_some())
}

pub(crate) fn active_endpoint(accept: impl Fn(u32) -> bool) -> anyhow::Result<Option<String>> {
    // SAFETY: all interfaces stay on this thread and drop before COM is uninitialized.
    // A caller already in an STA can use its existing apartment.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr != windows::Win32::Foundation::RPC_E_CHANGED_MODE { hr.ok()?; }
        let result = (|| {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let all = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let ids = (0..all.GetCount()?).map(|i| read_device_id(&all.Item(i)?));
            super::repair_policy::find_active_endpoint(ids, pnp::endpoint_parent, accept)
        })();
        if hr.is_ok() { windows::Win32::System::Com::CoUninitialize(); }
        result
    }
}

fn role_number(role: Role) -> i32 {
    match role {
        Role::Console => 0,
        Role::Multimedia => 1,
        Role::Communications => 2,
    }
}

/// Make `id` Windows' default for `roles`.
fn set_default(id: &PcOutputId, roles: &[Role]) -> Result<(), String> {
    for role in roles {
        crate::endpoint_name::set_default_endpoint(&id.0, role_number(*role)).map_err(|e| format!("{e:#}"))?;
    }
    info!("Windows' output is now {} for {:?}", id.0, roles);
    Ok(())
}

/// An app's name for the Volume mixer and its key: the name is its file
/// description ("Spotify", "Google Chrome"), else its file name without
/// ".exe"; the key is made from its file name ([`super::app_key`]) and is
/// empty where the program can't be read.
fn app_name_and_key(pid: u32) -> (String, String) {
    let Some(path) = program_path(pid) else {
        return (format!("Process {pid}"), String::new());
    };
    let name = file_description(&path).unwrap_or_else(|| {
        let file = path.rsplit('\\').next().unwrap_or(&path);
        file.strip_suffix(".exe").or_else(|| file.strip_suffix(".EXE")).unwrap_or(file).to_string()
    });
    (name, super::app_key(&path))
}

/// The full path of a process's program, where Windows lets this process
/// read it.
fn program_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    // SAFETY: the handle is checked and closed; the buffer and its length
    // are this function's own and stay alive for the call.
    let ok = unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let ok = QueryFullProcessImageNameW(h, 0, path.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        ok
    };
    ok.then(|| String::from_utf16_lossy(&path[..len as usize]))
}

/// The FileDescription in an executable's version resource.
fn file_description(path: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated; `data` is sized as Windows asked;
    // VerQueryValueW points into `data`, which outlives every read, and the
    // lengths it returns bound them.
    unsafe {
        let size = GetFileVersionInfoSizeW(wide.as_ptr(), std::ptr::null_mut());
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(wide.as_ptr(), 0, size, data.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let query = |sub: &str| -> Option<(*const u8, u32)> {
            let sub: Vec<u16> = sub.encode_utf16().chain(std::iter::once(0)).collect();
            let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            let mut len = 0u32;
            (VerQueryValueW(data.as_ptr().cast(), sub.as_ptr(), &mut ptr, &mut len) != 0 && !ptr.is_null())
                .then_some((ptr as *const u8, len))
        };
        let (t, tlen) = query("\\VarFileInfo\\Translation")?;
        if tlen < 4 {
            return None;
        }
        let lang = u16::from_le_bytes([*t, *t.add(1)]);
        let codepage = u16::from_le_bytes([*t.add(2), *t.add(3)]);
        let (p, n) = query(&format!("\\StringFileInfo\\{lang:04x}{codepage:04x}\\FileDescription"))?;
        let chars = std::slice::from_raw_parts(p as *const u16, n as usize);
        let end = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
        let text = String::from_utf16_lossy(&chars[..end]).trim().to_string();
        (!text.is_empty()).then_some(text)
    }
}

/// The platform's face to the engine.
struct Windows(Arc<Shared>);

impl Outputs for Windows {
    fn default_for(&self, role: Role) -> Option<PcOutputId> {
        let seen = self.0.seen.lock().unwrap();
        match role {
            Role::Console => seen.default.clone(),
            Role::Multimedia => seen.multimedia.clone(),
            Role::Communications => seen.calls.clone(),
        }
    }
    fn our_output(&self) -> Option<PcOutputId> {
        self.0.seen.lock().unwrap().ours.clone()
    }
    fn current_friendly(&self, id: &PcOutputId) -> Option<String> {
        let (tx, rx) = bounded(1);
        self.0.jobs.get()?.send(Job::CaptureName(id.clone(), tx)).ok()?;
        rx.recv_timeout(WAIT_FOR_WORKER).ok().flatten()
    }
    fn describe(&self, id: &PcOutputId) -> Option<OutputInfo> {
        self.0.seen.lock().unwrap().outputs.iter().find(|o| &o.id == id).cloned()
    }
    fn list(&self) -> Vec<OutputInfo> {
        self.0.seen.lock().unwrap().outputs.clone()
    }
    fn set_default(&self, id: &PcOutputId, roles: &[Role]) -> Result<(), String> {
        self.0.write(writes::defaults(id, roles))
    }
    fn volume(&self, id: &PcOutputId) -> Option<(u8, bool)> {
        self.0.seen.lock().unwrap().levels.get(id).copied()
    }
    fn set_volume(&self, id: &PcOutputId, level: Option<u8>, muted: Option<bool>) -> Result<(), String> {
        self.0.write(writes::volume(id, level, muted))
    }
}

impl AudioSessions for Windows {
    fn sessions(&self) -> Vec<AppAudio> {
        self.0.seen.lock().unwrap().sessions.clone()
    }
    fn peak(&self, output: &PcOutputId) -> f32 {
        self.0.seen.lock().unwrap().peaks.get(output).copied().unwrap_or(0.0)
    }
}

/// Windows can launch a repair even when its audio worker could not start.
struct WindowsDevice(Option<Arc<Shared>>);

impl OurDevice for WindowsDevice {
    fn can_repair(&self) -> bool { install::available_app(install::REPAIR_FILES).is_ok() }
    fn turned_off(&self) -> bool {
        self.0.as_ref().is_some_and(|audio| audio.seen.lock().unwrap().disabled_ours.is_some())
    }
    fn turn_on(&self) -> Result<(), String> {
        self.0.as_ref().ok_or("No Windows audio worker")?.write(vec![Change::TurnOn])
    }
    fn repair(&self, approved: &mut dyn FnMut()) -> super::RepairExit {
        repair::run(approved)
    }

    fn rename(&self, name: &str) -> Result<(), String> {
        if self.0.is_none() { return Ok(()); }
        let ticket = crate::endpoint_name::rename_endpoint(name);
        *LAST_RENAME.lock().unwrap() = ticket;
        Ok(())
    }
    fn settle(&self, max: Duration) {
        let ticket = *LAST_RENAME.lock().unwrap();
        crate::endpoint_name::wait_for_rename(ticket, max);
    }
}

static LAST_RENAME: Mutex<u64> = Mutex::new(0);

/// Where the sound goes back to, and the device's name, if the app ends
/// without quitting.
static HANDBACK: OnceLock<super::ending::HandbackPlans> = OnceLock::new();

fn output_ending() -> &'static Arc<super::OutputEnding> {
    static ENDING: OnceLock<Arc<super::OutputEnding>> = OnceLock::new();
    ENDING.get_or_init(Arc::default)
}

impl Handback for Windows {
    fn hand_back_now(&self) {
        if let Some(plans) = HANDBACK.get() { return_roles(&plans.current()); }
    }
    fn prepare(&self, plan: &super::HandbackPlan) {
        if let Some(plans) = HANDBACK.get() { plans.publish(plan.clone()); }
    }
}

fn crash_handback() {
    let Some(plan) = HANDBACK.get().and_then(|plans| plans.try_current()) else { return };
    return_roles(&plan);
    let _ = crate::endpoint_name::rename_endpoint_now(&plan.name);
}

fn session_handback() {
    let ending = output_ending();
    ending.begin();
    if let Some(plans) = HANDBACK.get() {
        let plan = plans.current();
        ending.finish(|| {
            return_roles(&plan);
        });
        let _ = crate::endpoint_name::rename_endpoint_now(&plan.name);
    }
}

/// Give Windows' roles back as `plan` says. The roles Windows still has on
/// the app's output afterwards, read from Windows itself.
fn return_roles(plan: &super::HandbackPlan) -> Vec<Role> {
    let lookup = || crate::endpoint_name::find_our_endpoint_id().ok().flatten().map(|id| PcOutputId::new(&id));
    let mut kept = Vec::new();
    // SAFETY: the enumerator and devices stay on this thread and are dropped
    // before a successful COM initialization is balanced.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Ok(e) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            kept = plan.return_roles(lookup, |role| {
                let role_id = windows::Win32::Media::Audio::ERole(role_number(role));
                e.GetDefaultAudioEndpoint(eRender, role_id).ok().and_then(|d| device_id(&d))
            }, |target, role| set_default(target, &[role]));
        }
        if hr.is_ok() { windows::Win32::System::Com::CoUninitialize(); }
    }
    if !kept.is_empty() {
        warn!("Windows kept {kept:?} on the app's output when the sound was given back");
    }
    kept
}

/// Which speaker each channel of `output` is: the channel mask of the
/// format Windows mixes its sound in. `None` when Windows doesn't say (the
/// output is gone, or its format names no speakers).
pub(crate) fn mix_channel_mask(output: &PcOutputId) -> Option<u32> {
    use windows::Win32::Media::Audio::{IAudioClient, WAVEFORMATEX, WAVEFORMATEXTENSIBLE};
    use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
    if output.as_str().contains('\0') {
        return None;
    }
    // SAFETY: the enumerator, the device and its client stay on this thread
    // and are dropped before a successful COM initialization is balanced.
    // GetMixFormat hands over one task-allocated format, which is freed
    // here; its extension is read only after its extent is checked.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mask = (|| {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = enumerator.GetDevice(&windows::core::HSTRING::from(output.as_str())).ok()?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
            let format: *mut WAVEFORMATEX = client.GetMixFormat().ok()?;
            let mask = format.as_ref().copied().and_then(|base| {
                let extended = u32::from(base.wFormatTag) == WAVE_FORMAT_EXTENSIBLE
                    && usize::from(base.cbSize) >= size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>();
                extended.then(|| format.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned().dwChannelMask)
            });
            CoTaskMemFree(Some(format.cast()));
            mask.filter(|mask| *mask != 0)
        })();
        if hr.is_ok() { windows::Win32::System::Com::CoUninitialize(); }
        mask
    }
}

/// Hand the sound back before the app's own panic hook runs (which records
/// what happened and logs it), unless the app's watcher is there to decide:
/// it keeps Windows on the app's output for the copy it starts again, or
/// gives Windows the PC's own output when it gives up.
fn install_crash_handback(windows: &Windows) {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let _ = HANDBACK.set(super::ending::HandbackPlans::new(super::HandbackPlan::before_driver(windows)));
        let earlier = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !crate::watcher::watcher_takes_over() {
                crash_handback();
            }
            earlier(info);
        }));
    });
}

/// What the watcher does when it gives the sound back, in its own process,
/// after the app has ended (by a panic, a fault, a kill: nothing is
/// expected of the app), as Quit does: give each of Windows' defaults that
/// is the app's output the PC's own output (the one Windows used last,
/// `used_last` most recent first, else by kind), return calls to their saved
/// output while it is present, and name the app's output
/// `name`. Nothing is paused. Returns where Windows plays afterwards;
/// `None`, having changed nothing more, once `alone` says a copy of the app
/// runs again (a person started one meanwhile: the sound is that copy's).
pub(crate) fn hand_back_for_watcher(used_last: &[PcOutputId], original: super::PlaybackBack, saved_calls: Option<PcOutputId>, name: &str, alone: &dyn Fn() -> bool) -> Option<crate::watcher::SoundAfter> {
    use crate::watcher::SoundAfter;
    let Some(shared) = Shared::start() else { return Some(SoundAfter::MayBeOnApp) };
    // Shared::start waits for the worker's first look only so long: until
    // it is done, nothing the worker read means anything.
    let until = std::time::Instant::now() + FIRST_LOOK_WITHIN;
    while shared.jobs.get().is_none() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    if shared.jobs.get().is_none() {
        warn!("watcher: Windows' outputs couldn't be read");
        return Some(SoundAfter::MayBeOnApp);
    }
    let w = Windows(shared);
    super::hand_back_for_watcher(&w, used_last, original, saved_calls, name, alone, &mut |plan| return_roles(plan), &mut || {
        if let Err(e) = crate::endpoint_name::rename_endpoint_now(name) {
            debug!("watcher: the app's output wasn't renamed: {e:#}");
        }
        // The worker looks every quarter second: read Windows' outputs again
        // after its next look.
        std::thread::sleep(LOOK_EVERY * 2);
    })
}

/// How long the watcher waits for the first look at Windows' outputs when
/// it gives the sound back.
const FIRST_LOOK_WITHIN: Duration = Duration::from_secs(4);

/// A hidden top-level window on its own thread: Windows sends it the
/// power and session messages every top-level window gets.
fn start_session_window() {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, RegisterClassW, TranslateMessage, MSG, WNDCLASSW,
        WS_OVERLAPPED,
    };
    let spawned = std::thread::Builder::new().name("stream-to-speaker-session".into()).spawn(|| {
        let class: Vec<u16> = "StreamToSpeakerSession\0".encode_utf16().collect();
        // SAFETY: the class name outlives the class and the window (it lives
        // for this thread, which runs the message loop until the app ends);
        // the window procedure is a plain `extern "system"` function; MSG is
        // written by GetMessageW before it is read.
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(session_window_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            if RegisterClassW(&wc) == 0 {
                warn!("no window for sleep and sign-out notices");
                return;
            }
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                warn!("no window for sleep and sign-out notices");
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
    if let Err(e) = spawned {
        warn!("no thread for sleep and sign-out notices: {e}");
    }
}

unsafe extern "system" fn session_window_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, WM_ENDSESSION, WM_POWERBROADCAST, WM_QUERYENDSESSION,
    };
    match msg {
        WM_POWERBROADCAST if wparam == PBT_APMSUSPEND as usize => {
            debug!("Windows is going to sleep");
            notices().tell(SystemEvent::Suspending);
            1
        }
        WM_POWERBROADCAST if wparam == PBT_APMRESUMEAUTOMATIC as usize => {
            debug!("Windows woke");
            notices().tell(SystemEvent::Resumed);
            1
        }
        // Signing out or shutting down is fine by this app.
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION if wparam != 0 => {
            // The process may end as soon as this returns: tell the watcher
            // first that this end is coming (a sign-out, a shutdown, or an
            // installer's Restart Manager closing the app), hand the sound
            // back here, then let the engine do the rest if it still can.
            crate::watcher::announce(crate::watcher::Announced::SessionEnd);
            info!("Windows is ending the session: giving the sound back");
            session_handback();
            notices().tell(SystemEvent::SessionEnding);
            0
        }
        // SAFETY: the arguments are the ones Windows passed in.
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
