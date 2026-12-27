//! The pipeline against a fake GitHub on loopback: the API, the release's
//! download address and the host it redirects to are one scripted HTTP
//! peer ([`FakeRenderer`]), told apart by the `Host` header that a
//! loopback transport sends in place of TLS. The signature check, the
//! drive and Setup are fakes that record what they were asked.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use sha2::{Digest, Sha256};
use url::Url;

use super::*;
use crate::fake_renderer::{FakeRenderer, Reply as Answer};

const TAG: &str = "v0.2.1";
const CDN: &str = "https://release-assets.githubusercontent.com/github-production-release-asset/1/abc?sig=x";

// -------------------------------------------------------------------------
// The fakes
// -------------------------------------------------------------------------

/// HTTP to the fake on loopback, for any `https://` address: the host goes
/// in the `Host` header, the path as it is.
struct Loopback {
    addr: SocketAddr,
    /// No network: every request fails as WinHTTP's would.
    down: AtomicBool,
    asked: Mutex<Vec<String>>,
}

struct LoopAnswer {
    status: u16,
    headers: Vec<(String, String)>,
    conn: BufReader<TcpStream>,
    left: Option<u64>,
}

impl Transport for Loopback {
    fn get(&self, url: &Url, accept: &str) -> Result<Box<dyn Reply>, String> {
        self.asked.lock().unwrap().push(url.to_string());
        if self.down.load(Ordering::SeqCst) {
            return Err("The server name or address could not be resolved".into());
        }
        let mut s = TcpStream::connect(self.addr).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let target = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        write!(s, "GET {target} HTTP/1.1\r\nHost: {}\r\nAccept: {accept}\r\nConnection: close\r\n\r\n", url.host_str().unwrap()).map_err(|e| e.to_string())?;
        let mut conn = BufReader::new(s);
        let mut line = String::new();
        conn.read_line(&mut line).map_err(|e| e.to_string())?;
        let status = line.split(' ').nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| format!("no status line: {line:?}"))?;
        let mut headers = Vec::new();
        loop {
            line.clear();
            conn.read_line(&mut line).map_err(|e| e.to_string())?;
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let left = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse().ok());
        Ok(Box::new(LoopAnswer { status, headers, conn, left }))
    }
}

impl Reply for LoopAnswer {
    fn status(&self) -> u16 {
        self.status
    }
    fn header(&self, name: &str) -> Option<String> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    }
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let max = match self.left {
            Some(0) => return Ok(0),
            Some(l) => (l as usize).min(buf.len()),
            None => buf.len(),
        };
        let n = self.conn.read(&mut buf[..max]).map_err(|e| e.to_string())?;
        if let Some(l) = &mut self.left {
            *l -= n as u64;
        }
        Ok(n)
    }
}

/// What the fake GitHub answers.
#[derive(Clone)]
struct Github {
    /// The API's status and body.
    api: (u16, String),
    /// Where the release's download address redirects.
    redirect: String,
    /// What the host it redirects to sends: head and body, as bytes.
    file: Vec<u8>,
    /// Wait this long before sending the file's body.
    pause: Duration,
    api_pause: Duration,
    api_captured: Option<crossbeam_channel::Sender<()>>,
}

/// The whole answer for a file: `200` with its length, then its bytes.
fn file_answer(bytes: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n", bytes.len()).into_bytes();
    out.extend_from_slice(bytes);
    out
}

fn release_json(tag: &str, setup: &[u8], size: u64) -> String {
    let v = tag.trim_start_matches('v');
    let digest: String = Sha256::digest(setup).iter().map(|b| format!("{b:02x}")).collect();
    format!(
        r#"{{"tag_name":"{tag}","html_url":"https://github.com/Mihonarium/StreamToSpeaker/releases/tag/{tag}","draft":false,"prerelease":false,
        "assets":[{{"name":"StreamToSpeakerSetup.exe","size":{size},"state":"uploaded","browser_download_url":"https://github.com/Mihonarium/StreamToSpeaker/releases/download/{tag}/StreamToSpeakerSetup.exe"}},
        {{"name":"StreamToSpeakerSetup-{v}.exe","size":{size},"state":"uploaded","digest":"sha256:{digest}",
         "browser_download_url":"https://github.com/Mihonarium/StreamToSpeaker/releases/download/{tag}/StreamToSpeakerSetup-{v}.exe"}}]}}"#
    )
}

/// A Setup's bytes: more than one read's worth.
fn setup_bytes() -> Vec<u8> {
    (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect()
}

fn publisher(name: &str) -> Publisher {
    Publisher { subject: format!("CN={name}, O={name}, C=GB").into_bytes(), name: name.into() }
}

struct FakeTrust {
    own: Option<Publisher>,
    verdict: Mutex<Verdict>,
    verify_gate: Mutex<Option<Receiver<()>>>,
    own_gate: Mutex<Option<Receiver<()>>>,
    /// What each check read through the handle it was given.
    read: Mutex<Vec<Vec<u8>>>,
}

impl Trust for FakeTrust {
    fn own_publisher(&self) -> Option<Publisher> {
        let gate = self.own_gate.lock().unwrap().take();
        if let Some(g) = gate { g.recv().unwrap(); }
        self.own.clone()
    }
    fn verify(&self, _: &Path, file: &File) -> Verdict {
        let gate = self.verify_gate.lock().unwrap().take();
        if let Some(g) = gate { g.recv().unwrap(); }
        let mut f = file;
        let mut bytes = Vec::new();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.read_to_end(&mut bytes).unwrap();
        self.read.lock().unwrap().push(bytes);
        self.verdict.lock().unwrap().clone()
    }
}

type Events = Arc<Mutex<Vec<String>>>;

struct FakeSystem {
    folder: PathBuf,
    install: Option<PathBuf>,
    free: Mutex<Option<u64>>,
    free_gate: Mutex<Option<Receiver<()>>>,
    start_fails: Mutex<Option<String>>,
    creating: Mutex<Option<Receiver<()>>>,
    exit: Mutex<Result<u32, String>>,
    /// While set, Setup runs until something is sent.
    gate: Mutex<Option<Receiver<()>>>,
    /// Each start: the file, the switches, and the bytes at that path then.
    started: Mutex<Vec<(PathBuf, Vec<OsString>, Vec<u8>)>>,
    events: Events,
}

struct FakeSetup {
    exit: Result<u32, String>,
    gate: Option<Receiver<()>>,
}

impl RunningSetup for FakeSetup {
    fn wait(&mut self) -> Result<u32, String> {
        if let Some(g) = &self.gate {
            let _ = g.recv();
        }
        self.exit.clone()
    }
}

impl System for FakeSystem {
    fn folder(&self) -> Option<PathBuf> {
        Some(self.folder.clone())
    }
    fn make_private(&self, dir: &Path) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())
    }
    fn free_bytes(&self, _: &Path) -> Option<u64> {
        let gate = self.free_gate.lock().unwrap().take();
        if let Some(g) = gate { g.recv().unwrap(); }
        *self.free.lock().unwrap()
    }
    fn install_dir(&self) -> Option<PathBuf> {
        self.install.clone()
    }
    fn start_setup(&self, setup: &Path, switches: &[OsString]) -> Result<Box<dyn RunningSetup>, String> {
        self.events.lock().unwrap().push("Setup starts".into());
        if let Some(g) = self.creating.lock().unwrap().take() { g.recv().unwrap(); }
        if let Some(why) = self.start_fails.lock().unwrap().clone() {
            return Err(why);
        }
        let bytes = fs::read(setup).unwrap();
        self.started.lock().unwrap().push((setup.to_path_buf(), switches.to_vec(), bytes));
        Ok(Box::new(FakeSetup { exit: self.exit.lock().unwrap().clone(), gate: self.gate.lock().unwrap().take() }))
    }
}

struct FakeHost {
    app: Option<Arc<crate::app::App>>,
    in_front: AtomicBool,
    current: Option<semver::Version>,
    quitting: AtomicBool,
    seen: Mutex<Vec<String>>,
    events: Events,
}

impl Host for FakeHost {
    fn current(&self) -> Option<semver::Version> {
        self.current.clone()
    }
    fn release_seen(&self, r: &ReleaseInfo) {
        self.seen.lock().unwrap().push(r.tag.clone());
    }
    fn closing_for_update(&self, on: bool) {
        self.events.lock().unwrap().push(if on { "closing for the update" } else { "not closing" }.into());
    }
    fn in_front(&self) -> bool { self.in_front.load(Ordering::Acquire) }
    fn quitting(&self) -> bool {
        self.app.as_ref().is_some_and(|a| a.is_shutting_down()) || self.quitting.load(Ordering::SeqCst)
    }
}

/// A folder of the test's own, removed afterwards.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!("sts-update-{}-{}-{:08x}", std::process::id(), N.fetch_add(1, Ordering::SeqCst), rand::random::<u32>()));
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Everything a test drives: GitHub, the parts, the app's side.
struct World {
    github: Arc<Mutex<Github>>,
    net: Arc<Loopback>,
    trust: Arc<FakeTrust>,
    system: Arc<FakeSystem>,
    host: Arc<FakeHost>,
    pipeline: Pipeline,
    setup: Vec<u8>,
    _server: FakeRenderer,
    tmp: TempDir,
}

impl World {
    /// GitHub offers 0.2.1 to an app at 0.2.0, signed by its publisher.
    fn new() -> World { Self::with_limits(Limits::default()) }

    fn with_limits(limits: Limits) -> World {
        let setup = setup_bytes();
        let github = Arc::new(Mutex::new(Github {
            api: (200, release_json(TAG, &setup, setup.len() as u64)),
            redirect: CDN.into(),
            file: file_answer(&setup),
            pause: Duration::ZERO,
            api_pause: Duration::ZERO,
            api_captured: None,
        }));
        let g = github.clone();
        let server = FakeRenderer::start(move |req| {
            let g = g.lock().unwrap().clone();
            match req.header("host").unwrap_or("") {
                "api.github.com" if req.target == crate::update_check::API_PATH => {
                    if let Some(captured) = g.api_captured { let _ = captured.try_send(()); }
                    Answer::raw(Vec::new()).then(g.api_pause, format!("HTTP/1.1 {} Answer\r\nContent-Length: {}\r\n\r\n{}", g.api.0, g.api.1.len(), g.api.1).into_bytes())
                }
                "github.com" => Answer::status(302, "Found", &[("Location", g.redirect.as_str())], ""),
                "release-assets.githubusercontent.com" | "objects.githubusercontent.com" => {
                    let split = g.file.windows(4).position(|w| w == b"\r\n\r\n").map_or(g.file.len(), |p| p + 4);
                    let split = (split + 32).min(g.file.len());
                    Answer::raw(g.file[..split].to_vec()).then(g.pause, g.file[split..].to_vec())
                }
                _ => Answer::status(404, "Not Found", &[], ""),
            }
        });
        let tmp = TempDir::new();
        let events: Events = Arc::default();
        let net = Arc::new(Loopback { addr: server.addr(), down: AtomicBool::new(false), asked: Mutex::default() });
        let trust = Arc::new(FakeTrust {
            verify_gate: Mutex::default(), own_gate: Mutex::default(),
            own: Some(publisher("Stream To Speaker")),
            verdict: Mutex::new(Verdict::Signed { publisher: publisher("Stream To Speaker"), version: Some([0, 2, 1, 0]) }),
            read: Mutex::default(),
        });
        let system = Arc::new(FakeSystem {
            folder: tmp.0.join("local").join(FOLDER),
            install: Some(tmp.0.join("Program Files").join("Stream To Speaker")),
            free_gate: Mutex::default(),
            free: Mutex::new(Some(10 * 1024 * 1024 * 1024)),
            start_fails: Mutex::new(None),
            creating: Mutex::default(),
            exit: Mutex::new(Ok(2)),
            gate: Mutex::new(None),
            started: Mutex::default(),
            events: events.clone(),
        });
        let host = Arc::new(FakeHost { app: None, in_front: AtomicBool::new(false), current: Some(semver::Version::new(0, 2, 0)), quitting: AtomicBool::new(false), seen: Mutex::default(), events });
        let pipeline = Pipeline::with_limits(Parts { net: net.clone(), trust: trust.clone(), system: system.clone() }, limits);
        assert!(pipeline.look(&*host), "a signed release build, installed where it runs");
        World { github, net, trust, system, host, pipeline, setup, _server: server, tmp }
    }

    fn set(&self, f: impl FnOnce(&mut Github)) {
        f(&mut self.github.lock().unwrap());
    }

    fn update_now(&self) -> bool {
        self.pipeline.update_now(self.host.clone(), Some("0.2.1".into()))
    }

    fn install(&self) -> bool {
        self.pipeline.install(self.host.clone())
    }

    /// Wait until no download and no Setup is under way.
    fn settled(&self) -> (Progress, Option<Stop>) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let v = self.pipeline.view();
            if !matches!(v.0, Progress::Downloading { .. } | Progress::Checking { .. } | Progress::Starting { .. } | Progress::SetupOpen { .. }) {
                return v;
            }
            assert!(Instant::now() < until, "still {v:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Every file under the downloads' folder.
    fn files(&self) -> Vec<PathBuf> {
        fn walk(p: &Path, out: &mut Vec<PathBuf>) {
            for e in fs::read_dir(p).into_iter().flatten().flatten() {
                if e.path().is_dir() {
                    walk(&e.path(), out);
                } else {
                    out.push(e.path());
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.system.folder, &mut out);
        out
    }

    fn asked(&self) -> Vec<String> {
        self.net.asked.lock().unwrap().clone()
    }

    fn events(&self) -> Vec<String> {
        self.system.events.lock().unwrap().clone()
    }
}

fn ready(v: &str) -> Progress {
    Progress::Ready { version: v.into() }
}

// -------------------------------------------------------------------------
// The way through
// -------------------------------------------------------------------------

#[test]
fn a_checked_setup_is_held_then_started_for_the_folder_the_app_is_in() {
    let w = World::new();
    assert!(w.update_now());
    assert_eq!(w.settled(), (ready("0.2.1"), None));
    // The API, the release's own address for this version's Setup, and the
    // host GitHub redirected to.
    assert_eq!(
        w.asked(),
        [
            "https://api.github.com/repos/Mihonarium/StreamToSpeaker/releases/latest",
            "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.1/StreamToSpeakerSetup-0.2.1.exe",
            CDN,
        ]
    );
    assert_eq!(*w.host.seen.lock().unwrap(), ["v0.2.1"], "the answer counts as a check");
    // The signature was checked on the bytes behind the held handle: the
    // downloaded ones, in one file of the downloads' folder.
    assert_eq!(*w.trust.read.lock().unwrap(), [w.setup.clone()]);
    let files = w.files();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0].file_name().unwrap(), "StreamToSpeakerSetup-0.2.1.exe");
    assert_eq!(fs::read(&files[0]).unwrap(), w.setup);

    // Install: the app notes that Setup is to close it, then starts Setup
    // from that file, telling it the folder the app is installed in.
    assert!(w.install());
    assert_eq!(w.settled(), (ready("0.2.1"), Some(Stop::SetupCancelled)), "approval declined: the app runs on, Setup stays ready");
    assert_eq!(w.events(), ["closing for the update", "Setup starts", "not closing"]);
    let started = w.system.started.lock().unwrap().clone();
    let install = w.system.install.clone().unwrap();
    assert_eq!(started, [(files[0].clone(), vec![OsString::from("/APPUPDATE"), OsString::from(format!("/DIR=\"{}\"", install.display()))], w.setup.clone())]);
    // GitHub was asked once more before Setup started.
    assert_eq!(w.asked().len(), 4);

    // Setup refused: its exit code is kept, Setup stays ready again.
    *w.system.exit.lock().unwrap() = Ok(7);
    assert!(w.install());
    assert_eq!(w.settled(), (ready("0.2.1"), Some(Stop::SetupStoppedEarly(7))));
    *w.system.start_fails.lock().unwrap() = Some("Access is denied".into());
    assert!(w.install());
    assert_eq!(w.settled(), (ready("0.2.1"), Some(Stop::SetupDidntStart("Access is denied".into()))));
    assert_eq!(w.events().iter().filter(|e| *e == "not closing").count(), 3, "every end withdraws the note: {:?}", w.events());

    // Cancel lets go of the checked Setup: nothing is left, nothing to say.
    w.pipeline.cancel();
    assert_eq!(w.pipeline.view(), (Progress::Idle, None));
    assert!(w.files().is_empty(), "{:?}", w.files());
    assert_eq!(fs::read_dir(&w.system.folder).unwrap().count(), 0, "the try's folder went too");
}

#[test]
fn setup_uses_app_update_and_the_recorded_folder() {
    assert_eq!(
        setup_switches(Path::new("C:\\Program Files\\Stream To Speaker\\")),
        ["/APPUPDATE", "/DIR=\"C:\\Program Files\\Stream To Speaker\""]
    );
    assert_eq!(setup_switches(Path::new("D:\\")), ["/APPUPDATE", "/DIR=\"D:\\\""]);
}

#[test]
fn a_second_click_does_nothing() {
    let w = World::new();
    w.set(|g| g.pause = Duration::from_millis(300));
    assert!(w.update_now());
    assert!(!w.update_now(), "a download is under way");
    assert_eq!(w.settled().0, ready("0.2.1"));
    assert!(!w.update_now(), "Setup is ready");
    assert_eq!(w.asked().iter().filter(|u| u.contains("api.github.com")).count(), 1);

    let (open, setup_ends) = crossbeam_channel::bounded::<()>(0);
    *w.system.gate.lock().unwrap() = Some(setup_ends);
    assert!(w.install());
    let until = Instant::now() + Duration::from_secs(10);
    while !matches!(w.pipeline.view().0, Progress::SetupOpen { .. }) {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(w.pipeline.view().0, Progress::SetupOpen { version: "0.2.1".into() });
    assert!(!w.install(), "Setup is open");
    w.pipeline.cancel();
    assert_eq!(w.pipeline.view().0, Progress::SetupOpen { version: "0.2.1".into() }, "Setup is cancelled in its own window");
    assert_eq!(w.files().len(), 1, "the file Setup runs from stays");
    drop(open);
    assert_eq!(w.settled().0, ready("0.2.1"));
    assert_eq!(w.system.started.lock().unwrap().len(), 1);
}

// -------------------------------------------------------------------------
// Where the file comes from
// -------------------------------------------------------------------------

#[test]
fn only_https_addresses_on_the_listed_hosts_are_followed() {
    let base = Url::parse("https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.1/x.exe").unwrap();
    let ok = |u: &str| allowed(Some(&base), u, DOWNLOAD_HOSTS).map(|u| u.to_string());
    assert_eq!(ok("https://release-assets.githubusercontent.com/a?b=c#frag").unwrap(), "https://release-assets.githubusercontent.com/a?b=c");
    assert_eq!(ok("https://RELEASE-ASSETS.githubusercontent.com:443/a").unwrap(), "https://release-assets.githubusercontent.com/a");
    assert_eq!(ok("/Mihonarium/StreamToSpeaker/releases/download/v0.2.1/y.exe").unwrap(), "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.1/y.exe");
    for (bad, named) in [
        ("http://release-assets.githubusercontent.com/a", "http://release-assets.githubusercontent.com"),
        ("https://evil.example/a", "https://evil.example"),
        ("https://release-assets.githubusercontent.com.evil.example/a", "https://release-assets.githubusercontent.com.evil.example"),
        ("https://user:pw@github.com/a", "https://user@github.com"),
        ("https://github.com:8443/a", "https://github.com:8443"),
        ("https://api.github.com/a", "https://api.github.com"),
        ("file:///C:/x", "file:"),
        ("//evil.example/a", "https://evil.example"),
    ] {
        assert_eq!(ok(bad), Err(Stop::OtherHost(named.into())), "{bad}");
    }
    let long = format!("https://{}.{}.com", "a".repeat(60), "b".repeat(60));
    assert_eq!(ok(&long), Err(Stop::OtherHost(long[..80].to_string())));
    assert_eq!(ok("https://["), Err(Stop::CantRead));
    assert!(allowed(None, "https://api.github.com/repos/x", API_HOSTS).is_ok());
    assert!(allowed(None, "https://github.com/repos/x", API_HOSTS).is_err());
}

#[test]
fn a_redirect_elsewhere_stops_before_anything_is_asked_there() {
    let w = World::new();
    w.set(|g| g.redirect = "https://evil.example/StreamToSpeakerSetup-0.2.1.exe".into());
    assert!(w.update_now());
    assert_eq!(w.settled(), (Progress::Idle, Some(Stop::OtherHost("https://evil.example".into()))));
    assert!(!w.asked().iter().any(|u| u.contains("evil")), "{:?}", w.asked());
    assert!(w.files().is_empty());

    // A redirect that never ends: the address, then at most MAX_HOPS more.
    let before = w.asked().len();
    w.set(|g| g.redirect = "https://github.com/again".into());
    assert!(w.update_now());
    assert_eq!(w.settled(), (Progress::Idle, Some(Stop::CantDownload("0.2.1".into()))));
    let hops = w.asked()[before..].iter().filter(|u| u.starts_with("https://github.com/")).count();
    assert_eq!(hops, MAX_HOPS + 1, "{:?}", w.asked());
}

#[test]
fn no_network_is_said_and_update_now_tries_again() {
    let w = World::new();
    w.net.down.store(true, Ordering::SeqCst);
    assert!(w.update_now());
    assert_eq!(w.settled(), (Progress::Idle, Some(Stop::CantReach("The server name or address could not be resolved".into()))));
    assert!(w.files().is_empty());
    w.net.down.store(false, Ordering::SeqCst);
    assert!(w.update_now());
    assert_eq!(w.settled(), (ready("0.2.1"), None), "the next try forgets the last one's reason");
    // GitHub answering with an error.
    let w = World::new();
    w.set(|g| g.api = (503, String::new()));
    assert!(w.update_now());
    assert_eq!(w.settled(), (Progress::Idle, Some(Stop::CantRead)));
}

// -------------------------------------------------------------------------
// What arrives
// -------------------------------------------------------------------------

#[test]
fn a_download_cut_short_is_never_used() {
    let w = World::new();
    let setup = w.setup.clone();
    w.set(|g| {
        // The whole length announced, half of it sent, then the end.
        let full = file_answer(&setup);
        g.file = full[..full.len() - setup.len() / 2].to_vec();
    });
    assert!(w.update_now());
    assert_eq!(w.settled(), (Progress::Idle, Some(Stop::BrokeOff)));
    assert!(w.files().is_empty(), "nothing of it is kept: {:?}", w.files());
    assert!(w.trust.read.lock().unwrap().is_empty(), "never checked, never run");
    // Starting over gets the whole file.
    w.set(|g| g.file = file_answer(&setup));
    assert!(w.update_now());
    assert_eq!(w.settled(), (ready("0.2.1"), None));
}

#[test]
fn what_arrives_must_be_the_file_the_release_lists() {
    let other: Vec<u8> = setup_bytes().iter().map(|b| b ^ 1).collect();
    let cases: Vec<(&str, Box<dyn Fn(&mut Github)>)> = vec![
        // Another file of the same length: its digest differs.
        ("digest", Box::new(move |g: &mut Github| g.file = file_answer(&other))),
        // Another length announced.
        ("length", Box::new(|g: &mut Github| g.file = file_answer(&setup_bytes()[1..]))),
        // More than listed, with no length announced.
        (
            "more",
            Box::new(|g: &mut Github| {
                let mut body = setup_bytes();
                body.extend_from_slice(b"and more");
                let mut answer = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
                answer.extend_from_slice(&body);
                g.file = answer;
            }),
        ),
    ];
    for (case, change) in cases {
        let w = World::new();
        w.set(|g| change(g));
        assert!(w.update_now());
        assert_eq!(w.settled(), (Progress::Idle, Some(Stop::Damaged)), "{case}");
        assert!(w.files().is_empty(), "{case}: {:?}", w.files());
    }
}

#[test]
fn a_release_without_a_setup_this_app_downloads_says_so() {
    let w = World::new();
    w.set(|g| g.api = (200, r#"{"tag_name":"v0.2.1","assets":[{"name":"StreamToSpeakerSetup.exe","size":5,"browser_download_url":"https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.1/StreamToSpeakerSetup.exe"}]}"#.into()));
    assert!(w.update_now());
    assert_eq!(w.settled(), (Progress::Idle, Some(Stop::NoSetup("0.2.1".into()))));
    // Listed larger than any Setup: not downloaded at all.
    let w = World::new();
    let setup = w.setup.clone();
    w.set(|g| g.api = (200, release_json(TAG, &setup, MAX_SETUP_BYTES + 1)));
    assert!(w.update_now());
    assert_eq!(w.settled(), (Progress::Idle, Some(Stop::NoSetup("0.2.1".into()))));
    assert_eq!(w.asked().len(), 1, "only the API: {:?}", w.asked());
}

#[test]
fn a_full_disk_stops_before_the_download() {
    let w = World::new();
    *w.system.free.lock().unwrap() = Some(w.setup.len() as u64);
    assert!(w.update_now());
    let (progress, stop) = w.settled();
    assert_eq!(progress, Progress::Idle);
    let Some(Stop::DiskFull { needed, .. }) = stop else { panic!("{stop:?}") };
    assert_eq!(needed, w.setup.len() as u64 + SPARE_BYTES);
    assert_eq!(w.asked().len(), 1, "the file wasn't asked for");
    assert!(w.files().is_empty());
    // A write that finds the drive full says the same.
    let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
    assert!(matches!(not_saved(full, &w.tmp.0, 9), Stop::DiskFull { needed: 9, .. }));
    if cfg!(windows) {
        // ERROR_DISK_FULL
        assert!(matches!(not_saved(std::io::Error::from_raw_os_error(112), &w.tmp.0, 9), Stop::DiskFull { .. }));
    }
    assert!(matches!(not_saved(std::io::Error::other("locked"), &w.tmp.0, 9), Stop::CantSave(_)));
}

// -------------------------------------------------------------------------
// The release, the signature, the version
// -------------------------------------------------------------------------

#[test]
fn a_withdrawn_release_isnt_downloaded_or_installed() {
    // The newest release is this app's version again.
    let w = World::new();
    let setup = w.setup.clone();
    w.set(|g| g.api = (200, release_json("v0.2.0", &setup, setup.len() as u64)));
    assert!(w.update_now());
    assert_eq!(w.settled(), (Progress::Idle, Some(Stop::Withdrawn("0.2.1".into()))));
    assert_eq!(*w.host.seen.lock().unwrap(), ["v0.2.0"], "the app learns what is newest now");
    for (status, body, stop) in [(404, "", Stop::CantRead), (403, "", Stop::RateLimited),
        (429, "", Stop::RateLimited), (200, "garbage", Stop::CantRead)] {
        w.set(|g| g.api = (status, body.into()));
        assert!(w.update_now());
        assert_eq!(w.settled(), (Progress::Idle, Some(stop)));
    }
    for code in [404, 410] {
        let w = World::new();
        w.set(|g| g.file = format!("HTTP/1.1 {code} Missing\r\nContent-Length: 0\r\n\r\n").into_bytes());
        assert!(w.update_now());
        assert_eq!(w.settled(), (Progress::Idle, Some(Stop::CantDownload("0.2.1".into()))));
        assert!(w.files().is_empty());
    }
    // Withdrawn after it was checked, before Install: Setup isn't started,
    // the checked file goes.
    let w = World::new();
    assert!(w.update_now());
    assert_eq!(w.settled().0, ready("0.2.1"));
    let setup = w.setup.clone();
    w.set(|g| g.api = (200, release_json("v0.2.2", &setup, setup.len() as u64)));
    assert!(w.install());
    assert_eq!(w.settled(), (Progress::Idle, Some(Stop::Withdrawn("0.2.1".into()))));
    assert!(w.system.started.lock().unwrap().is_empty());
    assert!(w.events().is_empty(), "the app wasn't told Setup would close it: {:?}", w.events());
    assert!(w.files().is_empty());
    // Taken down, or replaced by another file, under the same version after
    // it was checked: Setup isn't started from the copy here either.
    for (replace, stop) in [(false, Stop::NoSetup("0.2.1".into())), (true, Stop::Replaced("0.2.1".into()))] {
        let w = World::new();
        assert!(w.update_now());
        assert_eq!(w.settled().0, ready("0.2.1"));
        let mut other = w.setup.clone();
        other.push(0);
        let listed = if replace { release_json("v0.2.1", &other, other.len() as u64) } else { release_json("v0.2.1", &other, 0).replace("StreamToSpeakerSetup", "Notes") };
        w.set(|g| g.api = (200, listed));
        assert!(w.install());
        assert_eq!(w.settled(), (Progress::Idle, Some(stop)));
        assert!(w.system.started.lock().unwrap().is_empty());
        assert!(w.events().is_empty(), "the app wasn't told Setup would close it: {:?}", w.events());
        assert!(w.files().is_empty());
    }
    // GitHub can't be asked at Install: the checked Setup still installs.
    let w = World::new();
    assert!(w.update_now());
    assert_eq!(w.settled().0, ready("0.2.1"));
    w.net.down.store(true, Ordering::SeqCst);
    assert!(w.install());
    assert_eq!(w.settled(), (ready("0.2.1"), Some(Stop::SetupCancelled)));
    assert_eq!(w.system.started.lock().unwrap().len(), 1);
}

#[test]
fn only_a_newer_setup_signed_by_this_projects_publisher_is_kept() {
    for (verdict, stop) in [
        (Verdict::NotSigned("No signature was present in the subject (0x800B0100)".into()), Stop::NotSigned("0.2.1".into())),
        (Verdict::Signed { publisher: publisher("Someone Else"), version: Some([0, 2, 1, 0]) }, Stop::OtherPublisher("0.2.1".into())),
        (Verdict::CouldntCheck("The file could not be read (0x80092003)".into()), Stop::CouldntCheck("The file could not be read (0x80092003)".into())),
        // An older Setup, genuinely signed, put up as the newest release.
        (Verdict::Signed { publisher: publisher("Stream To Speaker"), version: Some([0, 1, 9, 0]) }, Stop::WrongVersion("0.2.1".into())),
        (Verdict::Signed { publisher: publisher("Stream To Speaker"), version: None }, Stop::WrongVersion("0.2.1".into())),
    ] {
        let w = World::new();
        *w.trust.verdict.lock().unwrap() = verdict.clone();
        assert!(w.update_now());
        assert_eq!(w.settled(), (Progress::Idle, Some(stop)), "{verdict:?}");
        assert!(w.files().is_empty(), "{verdict:?}: deleted, {:?}", w.files());
        assert!(!w.install(), "nothing to start");
    }
    // The same publisher under another display name is the same publisher.
    let w = World::new();
    let mut renamed = publisher("Stream To Speaker");
    renamed.name = "Stream To Speaker (renewed)".into();
    *w.trust.verdict.lock().unwrap() = Verdict::Signed { publisher: renamed, version: Some([0, 2, 1, 0]) };
    assert!(w.update_now());
    assert_eq!(w.settled(), (ready("0.2.1"), None));
}

#[test]
fn the_version_must_be_the_releases_and_newer_than_this_one() {
    let v = |s: &str| semver::Version::parse(s).unwrap();
    assert!(version_fits(Some([0, 2, 1, 0]), &v("0.2.1"), &v("0.2.0")));
    assert!(version_fits(Some([1, 0, 0, 7]), &v("1.0.0"), &v("0.9.9")));
    assert!(!version_fits(Some([0, 2, 0, 0]), &v("0.2.1"), &v("0.2.0")), "another version than the release's");
    assert!(!version_fits(Some([0, 2, 0, 0]), &v("0.2.0"), &v("0.2.0")), "not newer");
    assert!(!version_fits(Some([0, 1, 9, 0]), &v("0.1.9"), &v("0.2.0")), "older");
    assert!(!version_fits(None, &v("0.2.1"), &v("0.2.0")), "no version resource");
}

#[test]
fn a_file_changed_after_its_download_is_refused() {
    let w = World::new();
    let dir = w.tmp.0.join("try");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("StreamToSpeakerSetup-0.2.1.exe");
    fs::write(&path, &w.setup).unwrap();
    let sha256: [u8; 32] = Sha256::digest(&w.setup).into();
    fs::write(&path, b"something else").unwrap();
    let release = crate::update_check::parse_latest_release(&release_json(TAG, &w.setup, w.setup.len() as u64)).unwrap();
    let downloaded = Downloaded { file: Doomed(Some(path.clone())), len: w.setup.len() as u64, sha256 };
    let got = hold_and_check(&*w.trust, downloaded, RunDir(Some(dir.clone())), &publisher("Stream To Speaker"), &release, &semver::Version::new(0, 2, 0), Limits::default());
    assert!(matches!(got, Err(Stop::Damaged)));
    assert!(w.trust.read.lock().unwrap().is_empty(), "the signature isn't even looked at");
    assert!(!path.exists() && !dir.exists());
}

// -------------------------------------------------------------------------
// Stopping, quitting, cleaning up
// -------------------------------------------------------------------------

#[test]
fn cancel_stops_a_download_and_leaves_nothing() {
    let w = World::new();
    w.set(|g| g.pause = Duration::from_millis(400));
    assert!(w.update_now());
    let until = Instant::now() + Duration::from_secs(10);
    while !w.asked().iter().any(|u| u.starts_with(CDN)) {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    w.pipeline.cancel();
    assert_eq!(w.pipeline.view(), (Progress::Idle, None), "at once, with nothing to say");
    // The try ends by itself and takes its files with it.
    let until = Instant::now() + Duration::from_secs(10);
    while !w.files().is_empty() || fs::read_dir(&w.system.folder).map_or(0, |d| d.count()) > 0 {
        assert!(Instant::now() < until, "{:?}", w.files());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(w.pipeline.view(), (Progress::Idle, None), "its late end changes nothing");
    assert!(w.trust.read.lock().unwrap().is_empty());
    // Update now starts over.
    w.set(|g| g.pause = Duration::ZERO);
    assert!(w.update_now());
    assert_eq!(w.settled(), (ready("0.2.1"), None));
}

#[test]
fn quitting_during_a_download_leaves_nothing() {
    let w = World::new();
    w.set(|g| g.pause = Duration::from_millis(300));
    assert!(w.update_now());
    w.host.quitting.store(true, Ordering::SeqCst);
    assert_eq!(w.settled(), (Progress::Idle, None));
    assert!(w.files().is_empty(), "{:?}", w.files());
}

#[test]
fn earlier_downloads_are_cleaned_up() {
    let w = World::new();
    let old = w.system.folder.join("3-0123456789abcdef");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("StreamToSpeakerSetup-0.1.9.exe"), b"old").unwrap();
    fs::write(w.system.folder.join("StreamToSpeakerSetup-0.2.0.exe.partial"), b"half").unwrap();
    let p = Pipeline::new(w.pipeline.parts.clone());
    assert!(p.look(&*w.host));
    assert_eq!(fs::read_dir(&w.system.folder).unwrap().count(), 0);
    assert!(p.update_now(w.host.clone(), None));
    wait_until(|| matches!(p.view().0, Progress::Ready { .. }));
    let files = w.files();
    assert_eq!(files.len(), 1);
    // Not while a Setup is checked and held.
    assert!(p.look(&*w.host));
    assert_eq!(w.files(), files);
}

#[test]
fn only_a_signed_release_installed_where_it_runs_updates_in_place() {
    let w = World::new();
    let parts = || Parts { net: w.net.clone(), trust: w.trust.clone(), system: w.system.clone() };
    let fresh = Pipeline::new(parts());
    assert!(!fresh.installs_here(), "not looked at yet");
    assert!(!fresh.update_now(w.host.clone(), None));
    // A development build.
    let dev = FakeHost { app: None, in_front: AtomicBool::new(false), current: None, quitting: AtomicBool::new(false), seen: Mutex::default(), events: Events::default() };
    assert!(!Pipeline::new(parts()).look(&dev));
    // Not signed itself.
    let unsigned = Arc::new(FakeTrust { verify_gate: Mutex::default(), own_gate: Mutex::default(), own: None, verdict: Mutex::new(Verdict::NotSigned(String::new())), read: Mutex::default() });
    assert!(!Pipeline::new(Parts { net: w.net.clone(), trust: unsigned, system: w.system.clone() }).look(&*w.host));
    // Running from elsewhere than its install.
    let elsewhere = Arc::new(FakeSystem {
        folder: w.system.folder.clone(),
        install: None,
        free_gate: Mutex::default(),
        free: Mutex::new(None),
        start_fails: Mutex::new(None),
            creating: Mutex::default(),
        exit: Mutex::new(Ok(0)),
        gate: Mutex::new(None),
        started: Mutex::default(),
        events: Events::default(),
    });
    let p = Pipeline::new(Parts { net: w.net.clone(), trust: w.trust.clone(), system: elsewhere });
    assert!(!p.look(&*w.host));
    assert!(!p.update_now(w.host.clone(), None) && !p.install(w.host.clone()));
    assert!(w.asked().is_empty(), "none of them asked GitHub");
}

#[test]
fn a_held_setup_cant_be_changed_while_it_waits() {
    let w = World::new();
    assert!(w.update_now());
    assert_eq!(w.settled().0, ready("0.2.1"));
    let path = w.files().remove(0);
    // Windows refuses to open it for writing, or to rename or delete it,
    // while the app holds it (elsewhere nothing enforces share modes).
    if cfg!(windows) {
        assert!(fs::OpenOptions::new().write(true).open(&path).is_err());
        assert!(fs::rename(&path, path.with_extension("old")).is_err());
        assert!(fs::remove_file(&path).is_err());
    }
    assert_eq!(fs::read(&path).unwrap(), w.setup, "readers may read it");
}

fn wait_until(f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn setup_exit_codes_distinguish_cancellation_early_stop_and_failure() {
    for code in [2, 5] {
        assert_eq!(setup_ended(Ok(code)), Stop::SetupCancelled);
    }
    for code in [1, 3, 7, 8] {
        assert_eq!(setup_ended(Ok(code)), Stop::SetupStoppedEarly(code));
    }
    for code in [0, 4, 6, 99] {
        assert_eq!(setup_ended(Ok(code)), Stop::SetupFailed(Some(code)));
    }
    assert_eq!(setup_ended(Err("lost handle".into())), Stop::SetupFailed(None));
}

#[test]
fn only_a_quick_foreground_download_starts_setup() {
    for (front, limit, starts) in
        [(true, Duration::from_secs(60), true), (false, Duration::from_secs(60), false), (true, Duration::ZERO, false)]
    {
        let w = World::with_limits(Limits { auto_start: limit, ..Limits::default() });
        w.host.in_front.store(front, Ordering::Release);
        assert!(w.update_now());
        let (state, stop) = w.settled();
        assert_eq!(state, ready("0.2.1"));
        assert_eq!(stop, starts.then_some(Stop::SetupCancelled));
        assert_eq!(w.system.started.lock().unwrap().len(), usize::from(starts));
        assert_eq!(w.asked().len(), 3, "no recheck on auto-start");
    }
}

#[test]
fn install_keeps_the_checked_setup_on_unreadable_or_late_release() {
    for (status, body) in [(404, ""), (403, ""), (200, "garbage")] {
        let w = World::new();
        assert!(w.update_now());
        assert_eq!(w.settled().0, ready("0.2.1"));
        w.set(|g| g.api = (status, body.into()));
        assert!(w.install());
        assert_eq!(w.settled().1, Some(Stop::SetupCancelled));
    }
    let w = World::with_limits(Limits { recheck: Duration::from_millis(100), ..Limits::default() });
    assert!(w.update_now());
    assert_eq!(w.settled().0, ready("0.2.1"));
    w.set(|g| {
        g.api.1 = release_json("v0.3.0", &w.setup, w.setup.len() as u64);
        g.api_pause = Duration::from_millis(500);
    });
    assert!(w.install());
    assert!(matches!(w.pipeline.view().0, Progress::Starting { .. }));
    assert_eq!(w.settled().1, Some(Stop::SetupCancelled));
    std::thread::sleep(Duration::from_millis(550));
    assert_eq!(*w.host.seen.lock().unwrap(), [TAG]);
}

#[test]
fn cancel_or_quit_while_starting_never_launches_setup() {
    for quit in [false, true] {
        let w = World::new();
        assert!(w.update_now());
        assert_eq!(w.settled().0, ready("0.2.1"));
        w.set(|g| g.api_pause = Duration::from_millis(300));
        assert!(w.install());
        wait_until(|| w.asked().len() == 4);
        assert!(matches!(w.pipeline.view().0, Progress::Starting { .. }));
        if quit {
            w.pipeline.begin_quit(&w.host.quitting);
        } else {
            w.pipeline.cancel();
            assert!(w.files().is_empty());
        }
        assert_eq!(w.settled(), (Progress::Idle, None));
        std::thread::sleep(Duration::from_millis(350));
        assert!(w.system.started.lock().unwrap().is_empty());
        assert!(w.files().is_empty());
        assert_eq!(*w.host.seen.lock().unwrap(), [TAG]);
    }
}

#[test]
fn install_rechecks_the_held_signature() {
    for (verdict, stop) in [
        (Verdict::NotSigned("revoked".into()), Some(Stop::NotSigned("0.2.1".into()))),
        (Verdict::Signed { publisher: publisher("Other"), version: Some([0, 2, 1, 0]) }, Some(Stop::OtherPublisher("0.2.1".into()))),
        (Verdict::CouldntCheck("read failed".into()), None),
    ] {
        let w = World::new();
        assert!(w.update_now());
        assert_eq!(w.settled().0, ready("0.2.1"));
        *w.trust.verdict.lock().unwrap() = verdict;
        assert!(w.install());
        if let Some(stop) = stop {
            assert_eq!(w.settled(), (Progress::Idle, Some(stop)));
            assert!(w.system.started.lock().unwrap().is_empty());
            assert!(w.files().is_empty());
        } else {
            assert_eq!(w.settled().1, Some(Stop::SetupCancelled));
        }
        assert_eq!(w.trust.read.lock().unwrap().len(), 2);
    }
}

#[test]
fn bytes_arrive_before_windows_checks_the_signature() {
    let w = World::new();
    let (send, recv) = crossbeam_channel::bounded(1);
    *w.trust.verify_gate.lock().unwrap() = Some(recv);
    w.set(|g| g.pause = Duration::from_millis(300));
    assert!(w.update_now());
    wait_until(|| {
        matches!(w.pipeline.view().0, Progress::Downloading { version: Some(v), received, size: Some(n) }
        if v == "0.2.1" && received > 0 && received < n && n == w.setup.len() as u64)
    });
    let files = w.files();
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("StreamToSpeakerSetup-0.2.1.exe"));
    wait_until(|| matches!(w.pipeline.view().0, Progress::Checking { version } if version == "0.2.1"));
    send.send(()).unwrap();
    assert_eq!(w.settled().0, ready("0.2.1"));
}

#[test]
fn a_cancelled_worker_neither_removes_the_replacement_nor_publishes_its_old_release() {
    for before_lookup in [true, false] {
        let w = World::new();
        let (send, recv) = crossbeam_channel::bounded(1);
        let (got_api, captured) = crossbeam_channel::bounded(1);
        if before_lookup {
            *w.trust.own_gate.lock().unwrap() = Some(recv);
        } else {
            w.set(|g| {
                g.api_captured = Some(got_api);
                g.api_pause = Duration::from_millis(600);
                g.api.1 = release_json("v0.2.0", &w.setup, w.setup.len() as u64);
            });
        }
        assert!(w.update_now());
        if before_lookup {
            wait_until(|| w.trust.own_gate.lock().unwrap().is_none());
        } else {
            captured.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let old = {
            let st = w.pipeline.state.lock().unwrap();
            let Stage::Downloading(meter) = &st.stage else { panic!("old download") };
            Arc::downgrade(meter)
        };
        w.pipeline.cancel();
        w.set(|g| {
            g.api_captured = None;
            g.api_pause = Duration::ZERO;
            g.api.1 = release_json(TAG, &w.setup, w.setup.len() as u64);
        });
        let (resume, empty_folder) = crossbeam_channel::bounded(1);
        *w.system.free_gate.lock().unwrap() = Some(empty_folder);
        assert!(w.update_now());
        wait_until(|| w.system.free_gate.lock().unwrap().is_none());
        // The replacement has an empty directory but no file yet. The
        // cancelled worker must leave that directory and the offer alone.
        if before_lookup { send.send(()).unwrap(); }
        wait_until(|| old.upgrade().is_none());
        resume.send(()).unwrap();
        assert_eq!(w.settled().0, ready("0.2.1"));
        assert_eq!(*w.host.seen.lock().unwrap(), [TAG]);
        assert_eq!(w.files().len(), 1);
        assert_eq!(w.pipeline.view().0, ready("0.2.1"));
    }
}

#[test]
fn only_windows_sharing_and_access_errors_are_retried() {
    for (windows, code, expected) in [(true, 5, 2), (true, 32, 2), (false, 32, 1), (true, 2, 1)] {
        let mut calls = 0;
        let result = open_with_retry(
            || {
                calls += 1;
                if calls == 1 {
                    Err(std::io::Error::from_raw_os_error(code))
                } else {
                    Ok(())
                }
            },
            windows,
            Duration::from_secs(1),
            Duration::ZERO,
        );
        assert_eq!(calls, expected);
        assert_eq!(result.is_ok(), expected == 2);
    }
}

#[cfg(windows)]
#[test]
fn quitting_the_process_during_a_blocked_read_removes_partial_setup() {
    const CHILD: &str = "STS_TEST_QUIT_DOWNLOAD_DIR";
    if let Some(marker) = std::env::var_os(CHILD) {
        let mut w = World::new();
        let app = crate::app::App::for_tests();
        Arc::get_mut(&mut w.host).unwrap().app = Some(app.clone());
        w.set(|g| g.pause = Duration::from_secs(60));
        assert!(w.update_now());
        wait_until(|| matches!(w.pipeline.view().0, Progress::Downloading { received, .. } if received > 0));
        fs::write(marker, w.tmp.0.to_str().unwrap()).unwrap();
        app.request_shutdown();
        app.shut_down();
        // The worker still owns its file and socket when Quit ends the process.
        assert!(matches!(w.pipeline.view().0, Progress::Downloading { .. }));
        std::process::exit(0);
    }
    let parent = TempDir::new();
    let marker = parent.0.join("child-dir");
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "update_install::tests::quitting_the_process_during_a_blocked_read_removes_partial_setup"])
        .env(CHILD, &marker)
        .status()
        .unwrap();
    assert!(result.success());
    let child = TempDir(PathBuf::from(fs::read_to_string(marker).unwrap()));
    for run in fs::read_dir(child.0.join("local").join(FOLDER)).unwrap() {
        assert_eq!(fs::read_dir(run.unwrap().path()).unwrap().count(), 0, "Quit left an incomplete Setup");
    }
}

#[test]
fn failure_to_start_a_worker_preserves_the_retry_and_ignores_a_superseded_try() {
    let w = World::new();
    {
        let mut st = w.pipeline.state.lock().unwrap();
        st.run = 1;
        st.stage = Stage::Downloading(Arc::default());
    }
    w.pipeline.no_thread(0);
    assert!(matches!(w.pipeline.view(), (Progress::Downloading { .. }, None)));
    w.pipeline.no_thread(1);
    assert_eq!(w.pipeline.view(), (Progress::Idle, Some(Stop::NoThread)));
    assert!(w.update_now());
    assert_eq!(w.settled().0, ready("0.2.1"));
    let run = {
        let mut st = w.pipeline.state.lock().unwrap();
        let Stage::Ready(p) = &st.stage else { panic!("expected checked Setup") };
        st.stage = Stage::Starting(p.clone());
        st.run
    };
    w.pipeline.no_thread(run);
    assert_eq!(w.pipeline.view(), (ready("0.2.1"), Some(Stop::NoThread)));
    assert_eq!(w.files().len(), 1);
}

#[test]
fn about_offers_cancel_during_setup_creation_only_if_it_can_still_cancel() {
    use crate::settings::port::{Act, UpdateState, Updates};

    let pipeline = Pipeline::new(Parts::this_pc());
    pipeline.state.lock().unwrap().stage = Stage::Launching("0.2.1".into());
    let (progress, stop) = pipeline.view();
    let (state, stopped) = crate::settings::real::update_view(UpdateState::NeverChecked, progress, stop);
    let updates = Updates { state, stopped, installs_here: true, speaker: None, daily: None };
    let words = crate::settings::views::update_words(crate::model::text::Lang::English, &updates);
    if words.buttons.iter().any(|(_, action)| *action == Act::CancelInstall) {
        pipeline.cancel();
        assert_eq!(pipeline.view().0, Progress::Idle, "About offered Cancel but Setup is still starting");
    }
}

#[test]
fn cancel_during_process_creation_keeps_the_executable_and_starting_title() {
    let w = World::new();
    assert!(w.update_now());
    assert_eq!(w.settled().0, ready("0.2.1"));
    let (created, start) = crossbeam_channel::bounded(1);
    let (finish, wait) = crossbeam_channel::bounded(1);
    *w.system.creating.lock().unwrap() = Some(start);
    *w.system.gate.lock().unwrap() = Some(wait);
    assert!(w.install());
    wait_until(|| w.events().iter().any(|event| event == "Setup starts"));
    w.pipeline.cancel();
    assert_eq!(w.files().len(), 1);
    assert!(matches!(w.pipeline.view().0, Progress::Starting { .. }));
    created.send(()).unwrap();
    wait_until(|| matches!(w.pipeline.view().0, Progress::SetupOpen { .. }));
    finish.send(()).unwrap();
    assert_eq!(w.settled(), (ready("0.2.1"), Some(Stop::SetupCancelled)));
}

#[test]
fn setup_that_ends_restores_crash_restarts() {
    // The real announcement belongs to the process. Give it its own watcher
    // state even when the rest of the test suite runs concurrently.
    const CHILD: &str = "STS_TEST_SETUP_ANNOUNCEMENT";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "update_install::tests::setup_that_ends_restores_crash_restarts"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let w = World::new();
    assert!(w.update_now());
    assert_eq!(w.settled().0, ready("0.2.1"));
    assert!(!crate::watcher::end_is_announced());
    let (finish, wait) = crossbeam_channel::bounded(1);
    *w.system.gate.lock().unwrap() = Some(wait);
    assert!(w.install());
    wait_until(|| matches!(w.pipeline.view().0, Progress::SetupOpen { .. }));
    assert!(crate::watcher::end_is_announced());
    finish.send(()).unwrap();
    assert_eq!(w.settled().1, Some(Stop::SetupCancelled));
    assert!(!crate::watcher::end_is_announced());
}
