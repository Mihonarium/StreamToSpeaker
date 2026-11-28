//! Updating in place.
//!
//! *Update now* asks GitHub for the newest release, downloads its Setup and
//! has it checked; *Install* starts Setup. Setup asks Windows for approval,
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
//!    signature ([`Trust`]: WinVerifyTrust, revocation checked for every
//!    certificate below the root), and the certificate that signed it must
//!    name the same publisher as the certificate that signed the running app
//!    ([`Publisher`] says what is compared and why). Stops: a file that isn't
//!    signed, is signed by someone else, or was signed with a certificate
//!    that has been revoked (someone able to upload to the release without
//!    the signing key; a compromised download host).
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
//! Setup is started as the person, not elevated, with one switch,
//! `/DIR="<the folder the app is installed in>"` ([`setup_switches`]):
//!
//! - Inno Setup elevates itself: its loader starts Setup, which starts an
//!   elevated copy of itself, and Windows' approval prompt comes from that.
//!   When the approval is declined, Setup ends with exit code 2 and the app
//!   goes on running. Setup started elevated could not start the app again
//!   as the person after installing.
//! - `/DIR=` decides the folder: Inno Setup takes it before the folder of
//!   the earlier install, and on an update it skips its folder page
//!   (`DisableDirPage=auto`, its default, once it finds the earlier
//!   install). The app updates in place only when it runs from the folder
//!   Setup recorded, so the update lands where the app runs.
//! - Setup's own pages show (no `/SILENT`): an installer may start the app
//!   again only from its last page, which a silent install skips. Setup
//!   closes the app itself when it installs; the app never closes itself
//!   for an update, so if Setup doesn't run, the app keeps running.
//! - Just before Setup starts, the app saves the note that makes its next
//!   start one after an update, and withdraws it if Setup ends while the
//!   app still runs. Once Setup has started, the app tells the watcher that
//!   its coming end is announced (`announce_closing_for_update`): Setup ends
//!   the app without asking it, and a restart of this copy meanwhile would
//!   undo the update.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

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
/// Where a release's files come from: the address the release lists (on
/// `github.com`) and the hosts GitHub redirects release downloads to
/// (`release-assets.githubusercontent.com` today,
/// `objects.githubusercontent.com` before 2025).
pub const DOWNLOAD_HOSTS: &[&str] = &["github.com", "release-assets.githubusercontent.com", "objects.githubusercontent.com"];
/// The folder downloads are kept in, in the app's local folder.
pub const FOLDER: &str = "Updates";

/// Tells the watcher, which starts the app again after an end it wasn't
/// told of, that the coming end is announced: Setup has started, closes the
/// app to update it without asking the app, and starts the new version
/// itself. A restart of this copy in between would undo the update.
fn announce_closing_for_update() {
    // Calls crate::watcher::closing_for_update() once the watcher is part of this tree.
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
/// Windows shows as the verified publisher in its approval prompt. It stays
/// the same when the certificate is renewed, which brings a new certificate
/// and usually a new key every one to three years; comparing thumbprints or
/// keys would stop every update at each renewal. What it doesn't stop: a
/// certificate authority issuing a certificate with the same subject to
/// someone else, which would mislead Windows' own prompt as well.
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
    /// Windows couldn't finish the check (the revocation servers didn't
    /// answer, the file couldn't be read): its words.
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
    fn start_setup(&self, setup: &Path, switches: &[String]) -> Result<Box<dyn RunningSetup>, String>;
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
            Parts { net: Arc::new(win::WinHttp), trust: Arc::new(win::Authenticode), system: Arc::new(win::ThisPc) }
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
    fn start_setup(&self, _: &Path, _: &[String]) -> Result<Box<dyn RunningSetup>, String> {
        Err("Setup runs only on Windows".into())
    }
}

// -------------------------------------------------------------------------
// Why a try stopped
// -------------------------------------------------------------------------

/// Why *Update now* or *Install* didn't get further.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// GitHub couldn't be reached, or answered with an error: Windows'
    /// words, or `HTTP <status>`.
    Unreachable(String),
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
    /// What arrived isn't the file the release lists (size or digest).
    Damaged,
    /// Windows doesn't accept the signature, or someone else signed it.
    NotSigned,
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
    SetupFailed(u32),
    /// Stopped by the person or by the app quitting; never shown.
    Cancelled,
}

/// Inno Setup's exit code when it ended before installing: its approval
/// prompt declined, its wizard cancelled before the install began.
pub const SETUP_CANCELLED: u32 = 2;

// -------------------------------------------------------------------------
// Addresses and requests
// -------------------------------------------------------------------------

/// `url`, resolved against `base` when it is relative, if it is an HTTPS
/// address on one of `hosts`, on the standard port, without a user name or
/// password; else what it names instead (its host, or its scheme), to say.
pub fn allowed(base: Option<&Url>, url: &str, hosts: &[&str]) -> Result<Url, String> {
    let parsed = match base {
        Some(b) => b.join(url),
        None => Url::parse(url),
    }
    .map_err(|_| "an address that can't be read".to_string())?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    // `port()` is `None` for the scheme's own port, also when written out.
    let ok = parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && hosts.contains(&host.as_str());
    if !ok {
        return Err(if host.is_empty() { format!("{}:", parsed.scheme()) } else { host });
    }
    let mut url = parsed;
    url.set_fragment(None);
    Ok(url)
}

/// `GET url`, following redirects only to `hosts`, at most [`MAX_HOPS`].
pub fn fetch(net: &dyn Transport, url: &str, hosts: &[&str], accept: &str) -> Result<Box<dyn Reply>, Stop> {
    let mut at = allowed(None, url, hosts).map_err(Stop::OtherHost)?;
    for _ in 0..=MAX_HOPS {
        let reply = net.get(&at, accept).map_err(Stop::Unreachable)?;
        let status = reply.status();
        if !matches!(status, 301 | 302 | 303 | 307 | 308) {
            return Ok(reply);
        }
        let to = reply.header("location").ok_or_else(|| Stop::Unreachable(format!("HTTP {status}")))?;
        at = allowed(Some(&at), to.trim(), hosts).map_err(Stop::OtherHost)?;
    }
    Err(Stop::Unreachable("HTTP 3xx".into()))
}

/// The newest release as GitHub's API says it now; `None` when GitHub
/// says there is none.
fn latest(net: &dyn Transport) -> Result<Option<ReleaseInfo>, Stop> {
    let url = format!("https://{}{}", update_check::API_HOST, update_check::API_PATH);
    let mut reply = fetch(net, &url, API_HOSTS, "application/vnd.github+json")?;
    match reply.status() {
        200 => {}
        404 => return Ok(None),
        s => return Err(Stop::Unreachable(format!("HTTP {s}"))),
    }
    let mut body = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reply.read(&mut buf).map_err(Stop::Unreachable)?;
        if n == 0 {
            break;
        }
        if body.len() + n > MAX_API_BYTES {
            return Err(Stop::Unreachable("an answer too long to be GitHub's".into()));
        }
        body.extend_from_slice(&buf[..n]);
    }
    update_check::parse_latest_release(&String::from_utf8_lossy(&body)).map(Some).map_err(|e| Stop::Unreachable(format!("{e:#}")))
}

/// The version as people read it: the tag without its `v`.
fn shown(tag: &str) -> String {
    tag.trim().trim_start_matches(['v', 'V']).to_string()
}

// -------------------------------------------------------------------------
// The file
// -------------------------------------------------------------------------

/// A file deleted when this is dropped, unless it was kept.
struct Doomed(Option<PathBuf>);

impl Doomed {
    fn keep(mut self) -> PathBuf {
        self.0.take().expect("kept once")
    }
}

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
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 0);
    o.open(path)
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
fn download(parts: &Parts, asset: &SetupAsset, version: &str, dir: &Path, stop: &dyn Fn() -> bool) -> Result<Downloaded, Stop> {
    if asset.size == 0 || asset.size > MAX_SETUP_BYTES {
        return Err(Stop::NoSetup(version.to_string()));
    }
    let needed = asset.size + SPARE_BYTES;
    if parts.system.free_bytes(dir).is_some_and(|free| free < needed) {
        return Err(Stop::DiskFull { drive: drive_of(dir), needed });
    }
    // The guard is made first, so the file's handle is closed before the
    // guard deletes the file (Windows doesn't delete a file held open).
    let partial = Doomed(Some(dir.join(format!("{}.partial", asset.name))));
    let mut out = create_alone(partial.0.as_deref().expect("just made")).map_err(|e| not_saved(e, dir, needed))?;
    let mut reply = fetch(&*parts.net, &asset.url, DOWNLOAD_HOSTS, "application/octet-stream")?;
    match reply.status() {
        200 => {}
        404 | 410 => return Err(Stop::Withdrawn(version.to_string())),
        s => return Err(Stop::Unreachable(format!("HTTP {s}"))),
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
    }
    if got < asset.size {
        return Err(Stop::BrokeOff);
    }
    out.sync_all().map_err(|e| not_saved(e, dir, needed))?;
    drop(out);
    let sha256: [u8; 32] = hasher.finalize().into();
    if asset.sha256.is_some_and(|want| want != sha256) {
        return Err(Stop::Damaged);
    }
    let path = dir.join(&asset.name);
    let partial = partial.keep();
    if let Err(e) = std::fs::rename(&partial, &path) {
        let _ = std::fs::remove_file(&partial);
        return Err(not_saved(e, dir, needed));
    }
    Ok(Downloaded { file: Doomed(Some(path)), len: got, sha256 })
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
fn hold_and_check(trust: &dyn Trust, d: Downloaded, dir: RunDir, own: &Publisher, release: &ReleaseInfo, current: &semver::Version) -> Result<Prepared, Stop> {
    let path = d.file.0.clone().expect("downloaded");
    let file = open_held(&path).map_err(|e| Stop::CantSave(e.to_string()))?;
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
            Err(Stop::NotSigned)
        }
        Verdict::CouldntCheck(why) => Err(Stop::CouldntCheck(why)),
        Verdict::Signed { publisher, version } => {
            if publisher != *own {
                warn!("update: the download is signed by {}, not by {}", publisher.name, own.name);
                return Err(Stop::NotSigned);
            }
            if !version_fits(version, &release.version, current) {
                warn!("update: the download's version is {version:?}, the release's {}, this app's {current}", release.version);
                return Err(Stop::WrongVersion(shown(&release.tag)));
            }
            Ok(Prepared { file: Some(file), path: Some(d.file), dir: Some(dir), tag: release.tag.clone(), version: shown(&release.tag) })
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
pub fn setup_switches(install_dir: &Path) -> Vec<String> {
    vec![format!("/DIR=\"{}\"", install_dir.display())]
}

// -------------------------------------------------------------------------
// The pipeline
// -------------------------------------------------------------------------

/// Where an update in place stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Idle,
    /// Reading the release, downloading Setup or checking it.
    Downloading,
    /// Setup for `version` is checked and held.
    Ready { version: String },
    /// Setup for `version` was started and hasn't ended.
    SetupOpen { version: String },
}

#[derive(Default)]
enum Stage {
    #[default]
    Idle,
    Downloading {
        run: u64,
        cancel: Arc<AtomicBool>,
    },
    Ready(Prepared),
    SetupOpen(Prepared),
}

#[derive(Default)]
struct State {
    /// Counts the tries, so that the late end of a cancelled one is dropped.
    runs: u64,
    stage: Stage,
    stopped: Option<Stop>,
}

/// *Update now*, *Install* and *Cancel*, and where they stand. Every act
/// returns at once; the work runs on threads of its own.
pub struct Pipeline {
    parts: Parts,
    state: Arc<Mutex<State>>,
    /// The folder the app is installed in, once looked at
    /// ([`Pipeline::look`]); `None` inside when it doesn't update in place.
    here: OnceLock<Option<PathBuf>>,
}

impl Pipeline {
    pub fn new(parts: Parts) -> Pipeline {
        Pipeline { parts, state: Arc::default(), here: OnceLock::new() }
    }

    fn parts(&self) -> Parts {
        self.parts.clone()
    }

    /// Whether this app updates in place: a release build, validly signed,
    /// running from the folder Setup installed it in. `false` until
    /// [`Pipeline::look`] has run.
    pub fn installs_here(&self) -> bool {
        matches!(self.here.get(), Some(Some(_)))
    }

    /// Look, once, whether this app updates in place (it reads the app's
    /// own signature: call it off the window's thread).
    pub fn look(&self, host: &dyn Host) -> bool {
        self.here
            .get_or_init(|| {
                let parts = self.parts();
                let dir = host.current().and_then(|_| parts.system.install_dir()).filter(|_| parts.trust.own_publisher().is_some());
                info!("update: {}", if dir.is_some() { "updates install in place" } else { "updates open the download page" });
                dir
            })
            .is_some()
    }

    /// Where it stands, and why the last try stopped.
    pub fn view(&self) -> (Progress, Option<Stop>) {
        let st = self.state.lock().unwrap();
        let progress = match &st.stage {
            Stage::Idle => Progress::Idle,
            Stage::Downloading { .. } => Progress::Downloading,
            Stage::Ready(p) => Progress::Ready { version: p.version.clone() },
            Stage::SetupOpen(p) => Progress::SetupOpen { version: p.version.clone() },
        };
        (progress, st.stopped.clone())
    }

    /// Forget why the last try stopped (a new check, a skipped version).
    pub fn clear_stop(&self) {
        self.state.lock().unwrap().stopped = None;
    }

    /// Remove earlier downloads, when no try is under way (at the app's
    /// start).
    pub fn clean_up(&self) {
        let st = self.state.lock().unwrap();
        if matches!(st.stage, Stage::Idle) {
            if let Some(folder) = self.parts().system.folder() {
                remove_old(&folder);
            }
        }
    }

    /// *Update now*: read the newest release, download its Setup and check
    /// it. `wanted` is the version the person was offered. Nothing happens
    /// while a try is under way or ready (a second click), or when the app
    /// doesn't update in place.
    pub fn update_now(&self, host: Arc<dyn Host>, wanted: Option<String>) -> bool {
        if !self.installs_here() {
            return false;
        }
        let parts = self.parts();
        let cancel = Arc::new(AtomicBool::new(false));
        let run = {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.stage, Stage::Idle) {
                return false;
            }
            st.runs += 1;
            st.stage = Stage::Downloading { run: st.runs, cancel: cancel.clone() };
            st.stopped = None;
            st.runs
        };
        let state = self.state.clone();
        let spawned = std::thread::Builder::new().name("stream-to-speaker-update-download".into()).spawn(move || {
            let stop = || cancel.load(Ordering::Acquire) || host.quitting();
            let result = prepare(&parts, &*host, wanted, run, &stop);
            let mut st = state.lock().unwrap();
            if !matches!(&st.stage, Stage::Downloading { run: r, .. } if *r == run) {
                // Cancelled meanwhile: what this try made goes with `result`.
                return;
            }
            match result {
                Ok(p) => {
                    info!("update: Setup for {} is checked and ready", p.version);
                    st.stage = Stage::Ready(p);
                }
                Err(Stop::Cancelled) => st.stage = Stage::Idle,
                Err(stop) => {
                    info!("update: stopped: {stop:?}");
                    st.stage = Stage::Idle;
                    st.stopped = Some(stop);
                }
            }
        });
        if spawned.is_err() {
            let mut st = self.state.lock().unwrap();
            st.stage = Stage::Idle;
            st.stopped = Some(Stop::CantSave("no thread available".into()));
        }
        true
    }

    /// *Cancel*: stop the download (its file goes), or let go of the checked
    /// Setup (deleted). Setup itself, once started, is cancelled in its own
    /// window.
    pub fn cancel(&self) {
        let mut st = self.state.lock().unwrap();
        match std::mem::take(&mut st.stage) {
            Stage::Downloading { cancel, .. } => cancel.store(true, Ordering::Release),
            Stage::Ready(p) => drop(p),
            open @ Stage::SetupOpen(_) => {
                st.stage = open;
                return;
            }
            Stage::Idle => {}
        }
        // The person let it go: what stopped it before no longer matters.
        st.stopped = None;
    }

    /// *Install*: start the checked Setup. Once more, first: is it still the
    /// newest release? Then the app notes that Setup is to close it, and
    /// starts Setup; if Setup ends while the app still runs, the note is
    /// withdrawn and the Setup stays ready.
    pub fn install(&self, host: Arc<dyn Host>) -> bool {
        let Some(Some(install_dir)) = self.here.get().cloned() else { return false };
        let parts = self.parts();
        let (tag, version, path) = {
            let mut st = self.state.lock().unwrap();
            let p = match std::mem::take(&mut st.stage) {
                Stage::Ready(p) => p,
                // Not ready, or Setup already open (a second click).
                other => {
                    st.stage = other;
                    return false;
                }
            };
            let found = (p.tag.clone(), p.version.clone(), p.path().to_path_buf());
            st.stage = Stage::SetupOpen(p);
            st.stopped = None;
            found
        };
        let state = self.state.clone();
        let spawned = std::thread::Builder::new().name("stream-to-speaker-update-setup".into()).spawn(move || {
            let back = |stop: Option<Stop>| {
                let mut st = state.lock().unwrap();
                if let Stage::SetupOpen(p) = std::mem::take(&mut st.stage) {
                    st.stage = Stage::Ready(p);
                }
                st.stopped = stop;
            };
            // A release withdrawn since the download isn't installed. When
            // GitHub can't be asked, the checked Setup still installs.
            match latest(&*parts.net) {
                Ok(newest) => {
                    if let Some(r) = &newest {
                        host.release_seen(r);
                    }
                    if newest.as_ref().map(|r| r.tag.as_str()) != Some(tag.as_str()) {
                        info!("update: {tag} is no longer the newest release; its Setup is deleted");
                        let mut st = state.lock().unwrap();
                        drop(std::mem::take(&mut st.stage));
                        st.stopped = Some(Stop::Withdrawn(version));
                        return;
                    }
                }
                Err(e) => info!("update: couldn't ask GitHub again before Setup ({e:?}); installing the checked Setup"),
            }
            host.closing_for_update(true);
            info!("update: starting Setup for {version} for {}", install_dir.display());
            match parts.system.start_setup(&path, &setup_switches(&install_dir)) {
                Err(why) => {
                    host.closing_for_update(false);
                    back(Some(Stop::SetupDidntStart(why)));
                }
                Ok(mut setup) => {
                    // From now on Setup may end the app at any moment.
                    announce_closing_for_update();
                    let ended = setup.wait();
                    // Still running: Setup ended without closing this app.
                    host.closing_for_update(false);
                    info!("update: Setup ended without closing the app: {ended:?}");
                    back(Some(match ended {
                        Ok(SETUP_CANCELLED) => Stop::SetupCancelled,
                        Ok(code) => Stop::SetupFailed(code),
                        Err(why) => Stop::SetupDidntStart(why),
                    }));
                }
            }
        });
        if spawned.is_err() {
            let mut st = self.state.lock().unwrap();
            if let Stage::SetupOpen(p) = std::mem::take(&mut st.stage) {
                st.stage = Stage::Ready(p);
            }
            st.stopped = Some(Stop::SetupDidntStart("no thread available".into()));
        }
        true
    }
}

/// One try of *Update now*, up to a checked Setup.
fn prepare(parts: &Parts, host: &dyn Host, wanted: Option<String>, run: u64, stop: &dyn Fn() -> bool) -> Result<Prepared, Stop> {
    let current = host.current().ok_or_else(|| Stop::CouldntCheck("not a release build".into()))?;
    let own = parts.trust.own_publisher().ok_or_else(|| Stop::CouldntCheck("Windows doesn't accept this app's own signature".into()))?;
    let folder = parts.system.folder().ok_or_else(|| Stop::CantSave("no folder for the app's files".into()))?;
    parts.system.make_private(&folder).map_err(Stop::CantSave)?;
    remove_old(&folder);
    let dir = folder.join(format!("{run}-{:016x}", rand::random::<u64>()));
    std::fs::create_dir(&dir).map_err(|e| Stop::CantSave(e.to_string()))?;
    let dir = RunDir(Some(dir));
    let Some(release) = latest(&*parts.net)? else {
        // GitHub has no published release now.
        return Err(wanted.map_or_else(|| Stop::Unreachable("HTTP 404".into()), Stop::Withdrawn));
    };
    host.release_seen(&release);
    let version = shown(&release.tag);
    if !update_check::is_newer(&release.version, &current) {
        return Err(Stop::Withdrawn(wanted.unwrap_or(version)));
    }
    let asset = release.installer.clone().ok_or_else(|| Stop::NoSetup(version.clone()))?;
    if stop() {
        return Err(Stop::Cancelled);
    }
    let downloaded = download(parts, &asset, &version, dir.path(), stop)?;
    if stop() {
        return Err(Stop::Cancelled);
    }
    let prepared = hold_and_check(&*parts.trust, downloaded, dir, &own, &release, &current)?;
    if stop() {
        return Err(Stop::Cancelled);
    }
    Ok(prepared)
}
