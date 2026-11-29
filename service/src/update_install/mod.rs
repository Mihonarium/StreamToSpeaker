//! Updating in place.
//!
//! *Update now* asks GitHub for the newest release, downloads its Setup and
//! has Windows check it. A download checked within a minute starts Setup while the app is in
//! front. Otherwise *Install* starts the checked Setup. Setup asks Windows for approval,
//! closes the app, updates it in the folder it runs from and starts it
//! again. When Setup ends without closing the app (approval declined, Setup
//! cancelled or refused), the app goes on running, says what happened, and
//! the checked download stays ready.
//!
//! # What a download must pass before it is run
//!
//! Each check, and what it stops:
//!
//! 1. **This project's release, over HTTPS.** The release is read from
//!    GitHub's API when *Update now* is clicked, and again at *Install*. The
//!    file is the asset named `StreamToSpeakerSetup-<version>.exe`
//!    ([`update_check::setup_asset_name`]) at that release's own download
//!    address. Every request is HTTPS through WinHTTP, which checks the
//!    server's certificate against Windows' trusted roots. WinHTTP follows no
//!    redirect: [`fetch`] does, at most [`MAX_HOPS`], and only to the hosts
//!    GitHub serves release downloads from ([`DOWNLOAD_HOSTS`]). Stops:
//!    someone on the network handing over another file (an open Wi-Fi, a
//!    forged DNS answer, a captive portal); an API answer or a redirect that
//!    points somewhere else.
//! 2. **The file the release lists.** Its length must be the size the
//!    release lists for it (at most [`MAX_SETUP_BYTES`]), and its SHA-256 the
//!    digest GitHub lists for it (listed for files uploaded since mid-2025).
//!    A download that breaks off is deleted, never used. Stops: a cut-short
//!    or damaged file being taken for Setup; an answer that would fill the
//!    disk.
//! 3. **Kept where only this account can change it, and held.** Downloads
//!    go to a folder that only this Windows account, SYSTEM and
//!    administrators may change. From the moment the file is checked until
//!    Setup has been started from it, the app holds it open with read-only
//!    sharing: while that handle is open no process can write, replace,
//!    rename or delete the file, and the open itself fails while anything
//!    has the file open for writing. The bytes are hashed again through that
//!    handle, and Windows checks the signature through it. Stops: another
//!    account, or a program with fewer rights, swapping the file between
//!    the check and Setup's start (time of check against time of use).
//! 4. **Signed by this project.** Windows must accept its Authenticode
//!    signature. Windows checks revocation below the root when its servers
//!    answer. When they don't, Windows policy decides whether the signature
//!    counts. Both signatures must name the same publisher ([`Publisher`]).
//!    This checks files from the release even if a download host is compromised.
//! 5. **Newer.** The version in the file's version resource, which the
//!    signature covers, must be the release's version, and that newer than
//!    the running one. Stops: an older, genuinely signed Setup put up as the
//!    newest release, to bring back a version with known faults.
//!
//! An app that isn't validly signed itself (development and branch builds),
//! or doesn't run from the folder Setup installed it in, doesn't update in
//! place: its *Update now* opens the download page.
//!
//! # Starting Setup
//!
//! Setup is started as the person, not elevated, with `/APPUPDATE` and
//! `/DIR="<the folder the app is installed in>"` ([`setup_switches`]):
//!
//! - Inno Setup elevates itself: its loader starts Setup, which starts an
//!   elevated copy of itself, and Windows' approval prompt comes from that.
//!   When the approval is declined, Setup ends with exit code 2 and the app
//!   goes on running. Setup restarts the app with the original user’s rights.
//! - `/DIR=` decides the folder: Inno Setup takes it before the folder of
//!   the earlier install, and on an update it skips its folder page
//!   (`DisableDirPage=auto`, its default, once it finds the earlier
//!   install). The app updates in place only when it runs from the folder
//!   Setup recorded, so the update lands where the app runs.
//! - Setup runs with its window, not silently: the person sees the update
//!   go in. With `/APPUPDATE` it shows none of the pages before installing,
//!   starts the app again itself when it's done, and shows its last page
//!   only when that has something to say (a restart, a step that didn't
//!   work). Setup closes the app itself when it installs; the app never
//!   closes itself for an update, so if Setup doesn't run, the app keeps
//!   running.
//! - Just before Setup starts, the app saves the note that makes its next
//!   start one after an update, and withdraws it if Setup ends while the
//!   app still runs. Once Setup has started, the app tells the watcher that
//!   its coming end is announced. Setup ends the watcher and then the app,
//!   and the announcement covers an app that ends before its watcher. If
//!   Setup ends while this copy still runs, it restores crash restarts.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use log::{info, warn};
use sha2::{Digest, Sha256};
use url::Url;

use crate::update_check::{self, ReleaseInfo, SetupAsset};

#[cfg(windows)]
mod win;
#[cfg(test)]
mod tests;

/// The largest Setup downloaded (the real one is about 10 MB): an answer
/// can't fill the disk.
pub const MAX_SETUP_BYTES: u64 = 200 * 1024 * 1024;
/// Space left free on the drive after the download, at least.
const SPARE_BYTES: u64 = 32 * 1024 * 1024;
/// Redirects followed for one request, at most.
pub const MAX_HOPS: usize = 5;
/// The largest API answer read (the real one is about 10 KB).
const MAX_API_BYTES: usize = 1 << 20;
/// Where the release is read.
pub const API_HOSTS: &[&str] = &[update_check::API_HOST];
/// Where a release's files come from: the address for its tag (on
/// `github.com`) and the hosts GitHub redirects release downloads to
/// (`release-assets.githubusercontent.com` today,
/// `objects.githubusercontent.com` before 2025).
pub const DOWNLOAD_HOSTS: &[&str] = &["github.com", "release-assets.githubusercontent.com", "objects.githubusercontent.com"];
/// The folder downloads are kept in, in the app's local folder.
pub const FOLDER: &str = "Updates";

/// Setup can now end this copy while replacing it.
fn announce_closing_for_update() {
    crate::watcher::closing_for_update();
}

fn withdraw_closing_for_update() {
    crate::watcher::withdraw_announced_end();
}

// -------------------------------------------------------------------------
// What the pipeline needs from outside
// -------------------------------------------------------------------------

/// One HTTPS request; redirects are not followed (see [`fetch`]).
pub trait Transport: Send + Sync {
    /// `GET url`, with `accept` as its Accept header. `Err` when no answer
    /// came (no connection, a refused certificate, a timeout): Windows'
    /// words for it.
    fn get(&self, url: &Url, accept: &str) -> Result<Box<dyn Reply>, String>;
}

/// An answer whose body is read as it arrives.
pub trait Reply {
    fn status(&self) -> u16;
    /// The first header called `name` (any case).
    fn header(&self, name: &str) -> Option<String>;
    /// The next part of the body; `Ok(0)` at its end. `Err` when the
    /// connection broke.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String>;
}

/// Who signed a file, as its signing certificate names the publisher.
///
/// What is compared is the subject of the certificate that made the file's
/// primary signature (the X.509 name as encoded in the certificate, byte
/// for byte), and only after Windows has accepted both signatures, the
/// download's and the running app's. Why the subject: it is the identity
/// the certificate authority verified before issuing the certificate (for
/// the extended-validation certificate this project signs with: the
/// organisation, its registration number and jurisdiction), and it is what
/// Windows shows as the verified publisher in its approval prompt. The subject
/// usually stays the same at renewal. If it changes, every installed copy
/// reports a different publisher and offers the download page. Comparing keys
/// would stop updates even for a renewal with the same subject. A
/// certificate authority issuing the same subject to someone else would also
/// mislead Windows’ own publisher prompt.
#[derive(Clone)]
pub struct Publisher {
    /// The certificate's subject, encoded.
    pub subject: Vec<u8>,
    /// Its name as Windows shows it, for the log.
    pub name: String,
}

/// The same publisher: the same encoded subject.
impl PartialEq for Publisher {
    fn eq(&self, other: &Self) -> bool {
        self.subject == other.subject
    }
}

impl Eq for Publisher {}

impl std::fmt::Debug for Publisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Publisher({})", self.name)
    }
}

/// Windows' verdict on a file's signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Windows accepts the signature: who signed it, and the version in the
    /// file's version resource (`a.b.c.d`).
    Signed { publisher: Publisher, version: Option<[u16; 4]> },
    /// Windows doesn't accept it (none, broken, untrusted, revoked, expired
    /// without a timestamp): its words, for the log.
    NotSigned(String),
    /// Windows reported that it couldn't finish the check, for example a file read error.
    CouldntCheck(String),
}

/// The signature check: WinVerifyTrust on Windows.
pub trait Trust: Send + Sync {
    /// Who signed the running exe, when Windows accepts its signature.
    fn own_publisher(&self) -> Option<Publisher>;
    /// Windows' verdict on the file at `path`, read through `file`, which
    /// the caller holds open.
    fn verify(&self, path: &Path, file: &File) -> Verdict;
}

/// What this PC does for the pipeline.
pub trait System: Send + Sync {
    /// The folder downloads go to (not made here).
    fn folder(&self) -> Option<PathBuf>;
    /// Make `dir` if needed, so that only this Windows account, SYSTEM and
    /// administrators can change it; `Err` with why, when that can't be
    /// made sure of.
    fn make_private(&self, dir: &Path) -> Result<(), String>;
    /// Free bytes for this account on the drive of `dir`; `None` when
    /// Windows can't tell.
    fn free_bytes(&self, dir: &Path) -> Option<u64>;
    /// The folder Setup installed the app in, when the running exe is the
    /// installed one there.
    fn install_dir(&self) -> Option<PathBuf>;
    /// Start `setup` with `switches`, as this person (not elevated).
    fn start_setup(&self, setup: &Path, switches: &[OsString]) -> Result<Box<dyn RunningSetup>, String>;
}

/// Setup, started.
pub trait RunningSetup: Send {
    /// Wait until it ends: its exit code.
    fn wait(&mut self) -> Result<u32, String>;
}

/// The app's side.
pub trait Host: Send + Sync {
    /// The release version running; `None` for a build that isn't one.
    fn current(&self) -> Option<semver::Version>;
    /// GitHub's answer about the newest release, just read.
    fn release_seen(&self, release: &ReleaseInfo);
    /// `true` just before Setup starts; `false` when it ended and the app
    /// still runs.
    fn closing_for_update(&self, on: bool);
    /// A window of this process is in front.
    fn in_front(&self) -> bool;
    /// The app is quitting.
    fn quitting(&self) -> bool;
}

/// The pipeline's parts.
#[derive(Clone)]
pub struct Parts {
    pub net: Arc<dyn Transport>,
    pub trust: Arc<dyn Trust>,
    pub system: Arc<dyn System>,
}

impl Parts {
    /// This PC's: WinHTTP, WinVerifyTrust, and Setup started by
    /// CreateProcess. Elsewhere nothing installs.
    pub fn this_pc() -> Parts {
        #[cfg(windows)]
        {
            Parts { net: Arc::new(win::WinHttp::default()), trust: Arc::new(win::Authenticode), system: Arc::new(win::ThisPc) }
        }
        #[cfg(not(windows))]
        {
            Parts { net: Arc::new(Nowhere), trust: Arc::new(Nowhere), system: Arc::new(Nowhere) }
        }
    }
}

/// Off Windows: no network, no signature, no Setup.
#[cfg(not(windows))]
struct Nowhere;

#[cfg(not(windows))]
impl Transport for Nowhere {
    fn get(&self, _: &Url, _: &str) -> Result<Box<dyn Reply>, String> {
        Err("updates download only on Windows".into())
    }
}

#[cfg(not(windows))]
impl Trust for Nowhere {
    fn own_publisher(&self) -> Option<Publisher> {
        None
    }
    fn verify(&self, _: &Path, _: &File) -> Verdict {
        Verdict::CouldntCheck("signatures are checked only on Windows".into())
    }
}

#[cfg(not(windows))]
impl System for Nowhere {
    fn folder(&self) -> Option<PathBuf> {
        None
    }
    fn make_private(&self, _: &Path) -> Result<(), String> {
        Err("updates install only on Windows".into())
    }
    fn free_bytes(&self, _: &Path) -> Option<u64> {
        None
    }
    fn install_dir(&self) -> Option<PathBuf> {
        None
    }
    fn start_setup(&self, _: &Path, _: &[OsString]) -> Result<Box<dyn RunningSetup>, String> {
        Err("Setup runs only on Windows".into())
    }
}

// -------------------------------------------------------------------------
// Why a try stopped
// -------------------------------------------------------------------------

/// Why *Update now* or *Install* didn't get further.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    CantReach(String),
    RateLimited,
    CantRead,
    CantDownload(String),
    NoThread,
    /// A redirect or address on a host this app doesn't download from.
    OtherHost(String),
    /// The download broke off before it was complete.
    BrokeOff,
    /// Too little free space: the drive, and the bytes needed free.
    DiskFull { drive: String, needed: u64 },
    /// The download couldn't be kept: why.
    CantSave(String),
    /// That version is no longer the newest release.
    Withdrawn(String),
    /// The release of that version lists no Setup this app downloads.
    NoSetup(String),
    /// The release of that version lists another Setup now than the one
    /// that was downloaded and checked.
    Replaced(String),
    /// What arrived isn't the file the release lists (size or digest).
    Damaged,
    /// Windows doesn't accept the signature on Setup for this version.
    NotSigned(String),
    OtherPublisher(String),
    /// Windows couldn't finish checking the signature: why.
    CouldntCheck(String),
    /// The signed file isn't Setup for that version (newer than this one).
    WrongVersion(String),
    /// Setup couldn't be started: why.
    SetupDidntStart(String),
    /// Setup ended before changing anything (approval declined, Setup
    /// cancelled).
    SetupCancelled,
    /// Setup ended with this exit code and the app wasn't updated.
    SetupStoppedEarly(u32),
    SetupFailed(Option<u32>),
    /// Stopped by the person or by the app quitting; never shown.
    Cancelled,
}

fn setup_ended(exit: Result<u32, String>) -> Stop {
    match exit {
        Ok(2 | 5) => Stop::SetupCancelled,
        Ok(code @ (1 | 3 | 7 | 8)) => Stop::SetupStoppedEarly(code),
        Ok(code) => Stop::SetupFailed(Some(code)),
        Err(why) => {
            warn!("update: couldn't wait for Setup: {why}");
            Stop::SetupFailed(None)
        }
    }
}

// -------------------------------------------------------------------------
// Addresses and requests
// -------------------------------------------------------------------------

/// `url`, resolved against `base` when it is relative, if it is an HTTPS
/// address on one of `hosts`, on the standard port, without a user name or
/// password. A refused address includes the scheme, user, host and port,
/// without its password, path or query.
pub fn allowed(base: Option<&Url>, url: &str, hosts: &[&str]) -> Result<Url, Stop> {
    let parsed = match base {
        Some(b) => b.join(url),
        None => Url::parse(url),
    }
    .map_err(|_| Stop::CantRead)?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    // `port()` is `None` for the scheme's own port, also when written out.
    let ok = parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && hosts.contains(&host.as_str());
    if !ok {
        let mut address = format!("{}:", parsed.scheme());
        if !host.is_empty() {
            address.push_str("//");
            if !parsed.username().is_empty() {
                address.push_str(parsed.username());
                address.push('@');
            }
            address.push_str(&host);
            if let Some(port) = parsed.port() {
                address.push_str(&format!(":{port}"));
            }
        }
        return Err(Stop::OtherHost(address.chars().take(80).collect()));
    }
    let mut url = parsed;
    url.set_fragment(None);
    Ok(url)
}

/// `GET url`, following redirects only to `hosts`, at most [`MAX_HOPS`].
pub fn fetch(net: &dyn Transport, url: &str, hosts: &[&str], accept: &str) -> Result<Box<dyn Reply>, Stop> {
    let mut at = allowed(None, url, hosts)?;
    let mut hops = 0;
    loop {
        let reply = net.get(&at, accept).map_err(Stop::CantReach)?;
        if !matches!(reply.status(), 301 | 302 | 303 | 307 | 308) {
            return Ok(reply);
        }
        // An incomplete redirect chain is an unsuccessful response to this
        // particular request (reading a release or downloading its Setup).
        let Some(to) = reply.header("location") else { return Ok(reply) };
        at = allowed(Some(&at), to.trim(), hosts)?;
        if hops == MAX_HOPS { return Ok(reply); }
        hops += 1;
    }
}

/// Only a parsed release identifies the newest tag.
fn latest(net: &dyn Transport) -> Result<ReleaseInfo, Stop> {
    let url = format!("https://{}{}", update_check::API_HOST, update_check::API_PATH);
    let mut reply = fetch(net, &url, API_HOSTS, "application/vnd.github+json")?;
    match reply.status() {
        200 => {}
        403 | 429 => return Err(Stop::RateLimited),
        _ => return Err(Stop::CantRead),
    }
    let mut body = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reply.read(&mut buf).map_err(|_| Stop::CantRead)?;
        if n == 0 {
            break;
        }
        if body.len() + n > MAX_API_BYTES {
            return Err(Stop::CantRead);
        }
        body.extend_from_slice(&buf[..n]);
    }
    let json = std::str::from_utf8(&body).map_err(|_| Stop::CantRead)?;
    update_check::parse_latest_release(json).map_err(|_| Stop::CantRead)
}

// -------------------------------------------------------------------------
// The file
// -------------------------------------------------------------------------

/// A downloaded file removed when its owner lets it go.
struct Doomed(Option<PathBuf>);

impl Drop for Doomed {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// The folder of one try, removed with what is in it when this is dropped.
struct RunDir(Option<PathBuf>);

impl RunDir {
    fn path(&self) -> &Path {
        self.0.as_deref().expect("present until dropped")
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

/// A complete download whose length and digest matched the release's.
struct Downloaded {
    file: Doomed,
    len: u64,
    sha256: [u8; 32],
}

/// Create `path` for writing, failing if it exists; on Windows shared with
/// nobody while it is written.
fn create_alone(path: &Path) -> std::io::Result<File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::GENERIC_WRITE;
        use windows_sys::Win32::Storage::FileSystem::DELETE;
        o.access_mode(GENERIC_WRITE | DELETE).share_mode(0);
    }
    let file = o.open(path)?;
    #[cfg(windows)]
    win::delete_on_close(&file, true)?;
    Ok(file)
}

/// Open `path` read-only; on Windows shared for reading only, so that while
/// the handle is open nothing can write, rename or delete the file, and
/// the open fails if something has it open for writing already.
pub fn open_held(path: &Path) -> std::io::Result<File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ
        o.share_mode(0x1);
    }
    o.open(path)
}

/// A scanner can briefly hold the newly closed executable.
fn hold(path: &Path, limits: Limits) -> std::io::Result<File> {
    open_with_retry(|| open_held(path), cfg!(windows), limits.hold_retry, limits.hold_interval)
}

fn open_with_retry<T>(mut open: impl FnMut() -> std::io::Result<T>, windows: bool, limit: Duration, interval: Duration) -> std::io::Result<T> {
    let until = Instant::now() + limit;
    loop {
        match open() {
            Err(e) if windows && matches!(e.raw_os_error(), Some(5 | 32)) && Instant::now() < until => {
                std::thread::sleep(interval.min(until.saturating_duration_since(Instant::now())));
            }
            result => return result,
        }
    }
}

/// The drive of `dir` as people name it: `C:`.
fn drive_of(dir: &Path) -> String {
    match dir.components().next() {
        Some(std::path::Component::Prefix(p)) => p.as_os_str().to_string_lossy().into_owned(),
        _ => dir.ancestors().last().unwrap_or(dir).display().to_string(),
    }
}

/// What a failed write means: a full drive, or why the file couldn't be kept.
fn not_saved(e: std::io::Error, dir: &Path, needed: u64) -> Stop {
    // Windows' ERROR_HANDLE_DISK_FULL and ERROR_DISK_FULL.
    let full = e.kind() == std::io::ErrorKind::StorageFull || (cfg!(windows) && matches!(e.raw_os_error(), Some(39 | 112)));
    if full {
        Stop::DiskFull { drive: drive_of(dir), needed }
    } else {
        Stop::CantSave(e.to_string())
    }
}

/// Download `asset` into `dir`, checking what arrives against what the
/// release lists. `stop` is asked between reads.
fn download(parts: &Parts, asset: &SetupAsset, version: &str, dir: &Path, meter: &Meter, stop: &dyn Fn() -> bool) -> Result<Downloaded, Stop> {
    if asset.size == 0 || asset.size > MAX_SETUP_BYTES {
        return Err(Stop::NoSetup(version.to_string()));
    }
    let needed = asset.size + SPARE_BYTES;
    if parts.system.free_bytes(dir).is_some_and(|free| free < needed) {
        return Err(Stop::DiskFull { drive: drive_of(dir), needed });
    }
    // Drop the writer first. Only claim the path once this run has created it.
    let file;
    let path = dir.join(&asset.name);
    let mut out = create_alone(&path).map_err(|e| not_saved(e, dir, needed))?;
    file = Doomed(Some(path));
    let mut reply = fetch(&*parts.net, &asset.url, DOWNLOAD_HOSTS, "application/octet-stream")?;
    if reply.status() != 200 {
        return Err(Stop::CantDownload(version.to_owned()));
    }
    if let Some(len) = reply.header("content-length") {
        if len.trim().parse::<u64>().ok() != Some(asset.size) {
            return Err(Stop::Damaged);
        }
    }
    let mut hasher = Sha256::new();
    let mut got: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if stop() {
            return Err(Stop::Cancelled);
        }
        let n = reply.read(&mut buf).map_err(|_| Stop::BrokeOff)?;
        if n == 0 {
            break;
        }
        got += n as u64;
        if got > asset.size {
            return Err(Stop::Damaged);
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(|e| not_saved(e, dir, needed))?;
        meter.received.store(got, Ordering::Relaxed);
    }
    if got < asset.size {
        return Err(Stop::BrokeOff);
    }
    out.sync_all().map_err(|e| not_saved(e, dir, needed))?;
    let sha256: [u8; 32] = hasher.finalize().into();
    if asset.sha256.is_some_and(|want| want != sha256) {
        return Err(Stop::Damaged);
    }
    if stop() {
        return Err(Stop::Cancelled);
    }
    // A process that quits during a blocking read leaves no partial Setup.
    // Only a complete file may survive the close of its writing handle.
    #[cfg(windows)]
    win::delete_on_close(&out, false).map_err(|e| not_saved(e, dir, needed))?;
    drop(out);
    Ok(Downloaded { file, len: got, sha256 })
}

/// The length and SHA-256 of what `file` holds, read from its start.
fn digest_of(mut file: &File) -> std::io::Result<(u64, [u8; 32])> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut len = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        len += n as u64;
        hasher.update(&buf[..n]);
    }
    file.seek(SeekFrom::Start(0))?;
    Ok((len, hasher.finalize().into()))
}

/// The signed Setup is for `release`'s version, which is newer than
/// `current`.
pub fn version_fits(found: Option<[u16; 4]>, release: &semver::Version, current: &semver::Version) -> bool {
    let wanted = [release.major, release.minor, release.patch];
    found.is_some_and(|f| f.iter().zip(wanted).all(|(a, b)| u64::from(*a) == b)) && update_check::is_newer(release, current)
}

/// A checked Setup, held open until it has run (see the module's docs,
/// check 3); its file and folder go when this is dropped.
pub struct Prepared {
    file: Option<File>,
    path: Option<Doomed>,
    dir: Option<RunDir>,
    /// The release's tag.
    tag: String,
    /// The Setup as the release listed it when this one was downloaded.
    listed: Option<update_check::SetupAsset>,
    publisher: Publisher,
    /// The version as people read it.
    version: String,
}

impl Prepared {
    pub fn version(&self) -> &str {
        &self.version
    }

    fn path(&self) -> &Path {
        self.path.as_ref().and_then(|d| d.0.as_deref()).expect("held")
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        // The handle first: the file can't be deleted while it is held.
        drop(self.file.take());
        drop(self.path.take());
        drop(self.dir.take());
    }
}

/// Hold the download and have it checked (the module's docs, checks 3 to
/// 5).
fn hold_and_check(trust: &dyn Trust, d: Downloaded, dir: RunDir, own: &Publisher, release: &ReleaseInfo, current: &semver::Version, limits: Limits) -> Result<Prepared, Stop> {
    let path = d.file.0.clone().expect("downloaded");
    let file = hold(&path, limits).map_err(|e| Stop::CantSave(e.to_string()))?;
    // The bytes behind the held handle are the bytes that were downloaded
    // and matched: nothing changed the file between the download and now.
    let (len, sha256) = digest_of(&file).map_err(|e| Stop::CantSave(e.to_string()))?;
    if (len, sha256) != (d.len, d.sha256) {
        warn!("update: the download changed after it arrived");
        return Err(Stop::Damaged);
    }
    match trust.verify(&path, &file) {
        Verdict::NotSigned(why) => {
            warn!("update: Windows doesn't accept the download's signature: {why}");
            Err(Stop::NotSigned(update_check::shown_version(&release.tag)))
        }
        Verdict::CouldntCheck(why) => Err(Stop::CouldntCheck(why)),
        Verdict::Signed { publisher, version } => {
            if publisher != *own {
                warn!("update: the download is signed by {}, not by {}", publisher.name, own.name);
                return Err(Stop::OtherPublisher(update_check::shown_version(&release.tag)));
            }
            if !version_fits(version, &release.version, current) {
                warn!("update: the download's version is {version:?}, the release's {}, this app's {current}", release.version);
                return Err(Stop::WrongVersion(update_check::shown_version(&release.tag)));
            }
            Ok(Prepared { file: Some(file), path: Some(d.file), dir: Some(dir), tag: release.tag.clone(), listed: release.installer.clone(), publisher, version: update_check::shown_version(&release.tag) })
        }
    }
}

/// Remove every earlier download in `folder` (best effort: a file still in
/// use, such as a Setup that is running, stays until next time).
fn remove_old(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    for e in entries.flatten() {
        let path = e.path();
        let gone = match e.file_type() {
            Ok(t) if t.is_dir() => std::fs::remove_dir_all(&path),
            _ => std::fs::remove_file(&path),
        };
        if let Err(err) = gone {
            log::debug!("update: {} stays for now: {err}", path.display());
        }
    }
}

/// The switches Setup is started with (the module's docs, *Starting
/// Setup*).
pub fn setup_switches(install_dir: &Path) -> Vec<OsString> {
    let bytes = install_dir.as_os_str().as_encoded_bytes();
    let end = bytes.iter().rposition(|b| *b != b'\\').map_or(0, |i| i + 1);
    // Keep the separator of a drive root. All other trailing backslashes
    // belong to the uninstall entry rather than the recorded folder name.
    let root = end == 2 && bytes[1] == b':' && end < bytes.len();
    // SAFETY: this slice of the same OsStr ends at the original end or at
    // an ASCII backslash boundary, including on Windows with unpaired UTF-16.
    let folder = unsafe { OsStr::from_encoded_bytes_unchecked(&bytes[..end + usize::from(root)]) };
    let mut dir = OsString::from("/DIR=\"");
    dir.push(folder);
    dir.push("\"");
    vec![OsString::from("/APPUPDATE"), dir]
}

/// Time allowed for a foreground start, a release recheck and an exclusive writer.
#[derive(Clone, Copy)]
pub struct Limits {
    pub auto_start: Duration,
    pub recheck: Duration,
    pub hold_retry: Duration,
    pub hold_interval: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            auto_start: Duration::from_secs(60),
            recheck: Duration::from_secs(5),
            hold_retry: Duration::from_secs(2),
            hold_interval: Duration::from_millis(100),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Progress {
    #[default]
    Idle,
    Downloading {
        version: Option<String>,
        received: u64,
        size: Option<u64>,
    },
    Checking {
        version: String,
    },
    Ready {
        version: String,
    },
    Starting {
        version: String,
    },
    SetupOpen {
        version: String,
    },
}

#[derive(Default)]
struct Meter {
    release: OnceLock<(String, u64)>,
    received: AtomicU64,
    checking: AtomicBool,
}

impl Meter {
    fn progress(&self) -> Progress {
        let release = self.release.get();
        if self.checking.load(Ordering::Acquire) {
            if let Some((version, _)) = release {
                return Progress::Checking { version: version.clone() };
            }
        }
        Progress::Downloading {
            version: release.map(|(v, _)| v.clone()),
            received: self.received.load(Ordering::Relaxed),
            size: release.map(|(_, size)| *size),
        }
    }
}

#[derive(Default)]
enum Stage {
    #[default]
    Idle,
    Downloading(Arc<Meter>),
    Ready(Arc<Prepared>),
    Starting(Arc<Prepared>),
    Launching(String),
    SetupOpen(String),
}

#[derive(Default)]
struct State {
    run: u64,
    stage: Stage,
    stopped: Option<Stop>,
}

#[derive(Clone)]
pub struct Pipeline {
    parts: Parts,
    state: Arc<Mutex<State>>,
    // Quit and process creation take turns. No request, verification or wait
    // for Setup holds this lock.
    launch: Arc<Mutex<()>>,
    here: Arc<OnceLock<Option<PathBuf>>>,
    limits: Limits,
}

impl Pipeline {
    pub fn new(parts: Parts) -> Self {
        Self::with_limits(parts, Limits::default())
    }

    pub fn with_limits(parts: Parts, limits: Limits) -> Self {
        Self { parts, limits, state: Arc::default(), launch: Arc::default(), here: Arc::default() }
    }

    pub fn installs_here(&self) -> bool {
        matches!(self.here.get(), Some(Some(_)))
    }

    /// Clean abandoned downloads before the first update can start. From then
    /// on each worker owns only its own directory, including after Cancel.
    pub fn look(&self, host: &dyn Host) -> bool {
        self.here
            .get_or_init(|| {
                if let Some(folder) = self.parts.system.folder() {
                    if folder.exists() && self.parts.system.make_private(&folder).is_ok() {
                        remove_old(&folder);
                    }
                }
                let dir = host.current().and_then(|_| self.parts.system.install_dir()).filter(|_| self.parts.trust.own_publisher().is_some());
                info!("update: {}", if dir.is_some() { "updates install in place" } else { "updates open the download page" });
                dir
            })
            .is_some()
    }

    pub fn view(&self) -> (Progress, Option<Stop>) {
        let st = self.state.lock().unwrap();
        let progress = match &st.stage {
            Stage::Idle => Progress::Idle,
            Stage::Downloading(meter) => meter.progress(),
            Stage::Ready(p) => Progress::Ready { version: p.version.clone() },
            Stage::Starting(p) => Progress::Starting { version: p.version.clone() },
            Stage::Launching(version) => Progress::Starting { version: version.clone() },
            Stage::SetupOpen(version) => Progress::SetupOpen { version: version.clone() },
        };
        (progress, st.stopped.clone())
    }

    pub fn clear_stop(&self) {
        self.state.lock().unwrap().stopped = None;
    }

    pub(crate) fn begin_quit(&self, quitting: &AtomicBool) -> bool {
        let _gate = self.launch.lock().unwrap();
        !quitting.swap(true, Ordering::SeqCst)
    }

    pub fn update_now(&self, host: Arc<dyn Host>, wanted: Option<String>) -> bool {
        let Some(Some(dir)) = self.here.get().cloned() else { return false };
        let click = Instant::now();
        let meter = Arc::new(Meter::default());
        let run = {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.stage, Stage::Idle) || host.quitting() {
                return false;
            }
            st.run += 1;
            st.stage = Stage::Downloading(meter.clone());
            st.stopped = None;
            st.run
        };
        let pipeline = self.clone();
        let worker = std::thread::Builder::new().name("stream-to-speaker-update-download".into()).spawn(move || {
            let result = pipeline.prepare(&*host, wanted, run, &meter);
            let mut st = pipeline.state.lock().unwrap();
            if st.run != run {
                return;
            }
            match result {
                Ok(p) if !host.quitting() => {
                    let p = Arc::new(p);
                    if click.elapsed() < pipeline.limits.auto_start && host.in_front() {
                        st.stage = Stage::Starting(p);
                        drop(st);
                        pipeline.start(run, &*host, &dir);
                    } else {
                        st.stage = Stage::Ready(p);
                    }
                }
                Ok(_) | Err(Stop::Cancelled) => st.stage = Stage::Idle,
                Err(stop) => {
                    info!("update: stopped: {stop:?}");
                    st.stage = Stage::Idle;
                    st.stopped = Some(stop);
                }
            }
        });
        if worker.is_err() {
            self.no_thread(run);
        }
        true
    }

    fn prepare(&self, host: &dyn Host, wanted: Option<String>, run: u64, meter: &Meter) -> Result<Prepared, Stop> {
        let parts = &self.parts;
        let stop = || host.quitting() || self.state.lock().unwrap().run != run;
        let current = host.current().ok_or_else(|| Stop::CouldntCheck("not a release build".into()))?;
        let own = parts.trust.own_publisher().ok_or_else(|| Stop::CouldntCheck("Windows doesn’t accept this app’s own signature".into()))?;
        if stop() {
            return Err(Stop::Cancelled);
        }
        let release = latest(&*parts.net)?;
        {
            let st = self.state.lock().unwrap();
            if st.run != run || host.quitting() {
                return Err(Stop::Cancelled);
            }
            host.release_seen(&release);
        }
        let version = update_check::shown_version(&release.tag);
        if let Some(previous) = wanted.filter(|v| *v != version) {
            return Err(Stop::Withdrawn(previous));
        }
        if !update_check::is_newer(&release.version, &current) {
            // The check already published UpToDate. Nothing was withdrawn.
            return Err(Stop::Cancelled);
        }
        let asset = release.installer.as_ref().ok_or_else(|| Stop::NoSetup(version.clone()))?;
        let _ = meter.release.set((version.clone(), asset.size));
        let folder = parts.system.folder().ok_or_else(|| Stop::CantSave("no folder for the app’s files".into()))?;
        parts.system.make_private(&folder).map_err(Stop::CantSave)?;
        let dir = folder.join(format!("{run}-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).map_err(|e| Stop::CantSave(e.to_string()))?;
        let dir = RunDir(Some(dir));
        let downloaded = download(parts, asset, &version, dir.path(), meter, &stop)?;
        if stop() {
            return Err(Stop::Cancelled);
        }
        meter.checking.store(true, Ordering::Release);
        hold_and_check(&*parts.trust, downloaded, dir, &own, &release, &current, self.limits)
    }

    pub fn cancel(&self) {
        let mut st = self.state.lock().unwrap();
        if matches!(st.stage, Stage::Launching(_) | Stage::SetupOpen(_)) {
            return;
        }
        st.run += 1;
        st.stage = Stage::Idle;
        st.stopped = None;
    }

    pub fn install(&self, host: Arc<dyn Host>) -> bool {
        let Some(Some(dir)) = self.here.get().cloned() else { return false };
        let run = {
            let mut st = self.state.lock().unwrap();
            let Stage::Ready(p) = &st.stage else { return false };
            if host.quitting() {
                return false;
            }
            st.stage = Stage::Starting(p.clone());
            st.stopped = None;
            st.run
        };
        let pipeline = self.clone();
        let worker = std::thread::Builder::new().name("stream-to-speaker-update-setup".into()).spawn(move || {
            let net = pipeline.parts.net.clone();
            let (send, recv) = std::sync::mpsc::channel();
            let read = std::thread::Builder::new().name("stream-to-speaker-update-recheck".into()).spawn(move || {
                let _ = send.send(latest(&*net));
            });
            let newest = if read.is_ok() { recv.recv_timeout(pipeline.limits.recheck).ok().and_then(Result::ok) } else { None };
            let p = {
                let mut st = pipeline.state.lock().unwrap();
                if st.run != run {
                    return;
                }
                let Stage::Starting(p) = &st.stage else { return };
                if host.quitting() {
                    st.stage = Stage::Idle;
                    return;
                }
                if let Some(r) = newest {
                    host.release_seen(&r);
                    // The held Setup is run only while the release still
                    // lists that very file: a Setup taken down or replaced
                    // under the same version isn't run from the copy here.
                    let stop = if r.tag != p.tag {
                        Some(Stop::Withdrawn(p.version.clone()))
                    } else if r.installer.is_none() {
                        Some(Stop::NoSetup(p.version.clone()))
                    } else if r.installer != p.listed {
                        Some(Stop::Replaced(p.version.clone()))
                    } else {
                        None
                    };
                    if let Some(stop) = stop {
                        st.stopped = Some(stop);
                        st.stage = Stage::Idle;
                        return;
                    }
                }
                p.clone()
            };
            let refused = match pipeline.parts.trust.verify(p.path(), p.file.as_ref().expect("held Setup")) {
                Verdict::NotSigned(_) => Some(Stop::NotSigned(p.version.clone())),
                Verdict::Signed { publisher, .. } if publisher != p.publisher => Some(Stop::OtherPublisher(p.version.clone())),
                // An unfinished recheck doesn't invalidate the earlier check on this same held file.
                _ => None,
            };
            drop(p);
            if let Some(stop) = refused {
                let mut st = pipeline.state.lock().unwrap();
                if st.run == run {
                    st.stage = Stage::Idle;
                    st.stopped = Some(stop);
                }
                return;
            }
            pipeline.start(run, &*host, &dir);
        });
        if worker.is_err() {
            self.no_thread(run);
        }
        true
    }

    fn no_thread(&self, run: u64) {
        let mut st = self.state.lock().unwrap();
        if st.run != run {
            return;
        }
        st.stage = match &st.stage {
            Stage::Downloading(_) => Stage::Idle,
            Stage::Starting(p) => Stage::Ready(p.clone()),
            _ => return,
        };
        st.stopped = Some(Stop::NoThread);
    }

    fn start(&self, run: u64, host: &dyn Host, dir: &Path) {
        let gate = self.launch.lock().unwrap();
        let p = {
            let mut st = self.state.lock().unwrap();
            if st.run != run {
                return;
            }
            if host.quitting() {
                st.stage = Stage::Idle;
                return;
            }
            let Stage::Starting(p) = &st.stage else { return };
            let p = p.clone();
            st.stage = Stage::Launching(p.version.clone());
            p
        };
        host.closing_for_update(true);
        let started = self.parts.system.start_setup(p.path(), &setup_switches(dir));
        let stop = match started {
            Err(why) => {
                drop(gate);
                Stop::SetupDidntStart(why)
            }
            Ok(mut setup) => {
                announce_closing_for_update();
                self.state.lock().unwrap().stage = Stage::SetupOpen(p.version.clone());
                drop(gate);
                let ended = setup.wait();
                withdraw_closing_for_update();
                setup_ended(ended)
            }
        };
        host.closing_for_update(false);
        let mut st = self.state.lock().unwrap();
        st.stage = Stage::Ready(p);
        st.stopped = Some(stop);
    }
}
