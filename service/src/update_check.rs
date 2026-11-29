//! Once-a-day "is there a newer release?" check against GitHub.
//!
//! The boring, well-trodden shape for a desktop app:
//!
//! - **Source of truth:** the GitHub Releases API,
//!   `GET /repos/<owner>/<repo>/releases/latest`. It returns the newest
//!   *published, non-prerelease* release, so drafts and the `driver-v*`
//!   prerelease entries are excluded server-side (and rejected again here,
//!   defensively).
//! - **Version compared:** [`crate::release_version`] — the git tag CI
//!   baked into this exe via `STS_RELEASE_VERSION` — never
//!   `CARGO_PKG_VERSION`. The crate version and the release tag are
//!   independent (crate 0.6.0 vs tag v0.1.4 when this was written), so
//!   comparing the crate version would report "up to date" forever. A
//!   build without a baked tag is a dev build and never checks.
//! - **Transport:** WinHTTP, the OS HTTPS stack — system certificate
//!   store, system proxy settings and TLS policy apply, and we ship no
//!   TLS library of our own. There is deliberately no non-Windows fetch:
//!   the product is Windows-only, and everything *except* the fetch is
//!   unit-tested cross-platform.
//! - **Cadence:** one check ~20 s after launch (never on the startup
//!   path), then at most once per 24 h, persisted across launches. One
//!   unauthenticated request a day is nothing against GitHub's 60/h
//!   per-IP limit, so there is no ETag / conditional-request machinery.
//! - **Privacy:** a plain GET carrying only a `User-Agent` with the app
//!   version; GitHub sees the IP address as for any web request. The
//!   About page's switch turns the check off (`check_for_updates`).
//! - **Nothing downloads or installs by itself.** The check only tells the
//!   person; *Update now* downloads Setup and has it checked
//!   ([`crate::update_install`]), and Setup runs only when they click
//!   *Install*.

use anyhow::{bail, Context, Result};
use std::time::Duration;

/// GitHub `owner/repo`.
pub const REPO: &str = "Mihonarium/StreamToSpeaker";
/// API host for [`API_PATH`].
pub const API_HOST: &str = "api.github.com";
/// The "latest release" endpoint (published, non-prerelease only).
pub const API_PATH: &str = "/repos/Mihonarium/StreamToSpeaker/releases/latest";
/// Human landing page, used when a release carries no `html_url`.
pub const RELEASES_PAGE: &str = "https://github.com/Mihonarium/StreamToSpeaker/releases/latest";

/// The name of a release's Setup: `StreamToSpeakerSetup-<version>.exe`,
/// the version being the tag without its `v`. Release builds attach it
/// beside the service exe and a copy under the stable name
/// `StreamToSpeakerSetup.exe` (see `.github/scripts/release_draft.py`);
/// the versioned name ties the file to the release it belongs to, and a
/// fallback build with a test-signed driver (`…-testsigned.exe`, published
/// only as a pre-release) never matches it.
pub fn setup_asset_name(tag: &str) -> String {
    format!("StreamToSpeakerSetup-{}.exe", shown_version(tag))
}

/// A release's version as people read it: its tag without the `v`.
pub fn shown_version(tag: &str) -> String {
    tag.trim().trim_start_matches(['v', 'V']).to_string()
}
pub fn same_version(a: &str, b: &str) -> bool {
    parse_tag_version(a).ok().is_some_and(|version| parse_tag_version(b).ok() == Some(version))
}

/// Minimum spacing between automatic checks.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Wait after launch before the first automatic check.
pub const STARTUP_DELAY: Duration = Duration::from_secs(20);
/// Refuse to buffer more than this from the API (the real body is ~10 KB).
#[cfg(windows)]
const MAX_BODY_BYTES: usize = 1 << 20;

/// What the API told us about the newest release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// Git tag, e.g. `v0.1.4`.
    pub tag: String,
    /// The tag parsed as a version.
    pub version: semver::Version,
    /// Release page for humans (notes, checksums, all assets).
    pub url: String,
    /// The release's Setup ([`setup_asset_name`]), if it lists one.
    pub installer: Option<SetupAsset>,
}

/// A release's Setup as the API lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupAsset {
    pub name: String,
    /// Its download address, built by rule: this repository's download
    /// path for the release's tag and the name.
    pub url: String,
    /// Its size in bytes.
    pub size: u64,
    /// The SHA-256 GitHub computed when it was uploaded (listed for
    /// assets uploaded since mid-2025).
    pub sha256: Option<[u8; 32]>,
}

/// `v0.1.4` / `V0.1.4` / `0.1.4` → `0.1.4`. Rejects anything that isn't a
/// version once the `v` is gone (e.g. `driver-v1.1.0.204`).
pub fn parse_tag_version(tag: &str) -> Result<semver::Version> {
    let stripped = tag.trim().trim_start_matches(['v', 'V']);
    semver::Version::parse(stripped).with_context(|| format!("release tag {tag:?} is not a version"))
}

/// The version this exe *is*, for comparison — `None` for dev builds.
pub fn current_version() -> Option<semver::Version> {
    crate::release_version().and_then(|v| semver::Version::parse(v).ok())
}

/// Strict semver ordering, so `0.1.5-rc.1` is *not* newer than `0.1.5`.
pub fn is_newer(latest: &semver::Version, current: &semver::Version) -> bool {
    latest > current
}

/// The newer release the banner should offer, if any — pure so it can be
/// tested: `latest_tag` is the cached newest tag, `skipped_tag` the one
/// the user dismissed for good, `hidden_until` the "Later" snooze.
pub fn banner_candidate(
    current: &semver::Version,
    latest_tag: &str,
    skipped_tag: Option<&str>,
    hidden_until: Option<u64>,
    now_unix: u64,
) -> Option<semver::Version> {
    let latest = parse_tag_version(latest_tag).ok()?;
    if !is_newer(&latest, current) {
        return None;
    }
    if skipped_tag.is_some_and(|tag| same_version(tag, latest_tag)) {
        return None;
    }
    if matches!(hidden_until, Some(t) if now_unix < t) {
        return None;
    }
    Some(latest)
}

/// Release pages and downloads of this repository; any other URL the
/// API hands back is ignored.
const RELEASE_PAGE_PREFIX: &str = "https://github.com/Mihonarium/StreamToSpeaker/releases/";
const RELEASE_DOWNLOAD_PREFIX: &str =
    "https://github.com/Mihonarium/StreamToSpeaker/releases/download/";

/// `url` lies under `prefix`, has no `..` segment, and is safe to hand to
/// the shell (see [`crate::is_openable_url`]).
fn is_release_url(url: &str, prefix: &str) -> bool {
    url.strip_prefix(prefix).is_some_and(|rest| {
        !rest.is_empty()
            && rest.split('/').all(|seg| seg != "..")
            && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~/%".contains(&b))
    }) && crate::is_openable_url(url)
}

/// Parse the `releases/latest` JSON body.
pub fn parse_latest_release(json: &str) -> Result<ReleaseInfo> {
    let v: serde_json::Value = serde_json::from_str(json).context("release JSON")?;
    if v["draft"].as_bool() == Some(true) || v["prerelease"].as_bool() == Some(true) {
        bail!("latest release is a draft or prerelease");
    }
    let tag = v["tag_name"].as_str().context("release JSON has no tag_name")?;
    let version = parse_tag_version(tag)?;
    let url = v["html_url"]
        .as_str()
        .filter(|u| is_release_url(u, RELEASE_PAGE_PREFIX))
        .unwrap_or(RELEASES_PAGE)
        .to_string();
    let name = setup_asset_name(tag);
    // The address is built by rule, this repository's download path for
    // this tag, and only the size and digest are taken from the asset the
    // release lists under that name: the file can't be another release's or
    // another repository's, and after a rename of the repository GitHub
    // still redirects this address while the API lists the new one.
    let download = format!("{RELEASE_DOWNLOAD_PREFIX}{tag}/{name}");
    let installer = v["assets"].as_array().and_then(|assets| {
        let a = assets.iter().find(|a| a["name"].as_str() == Some(name.as_str()))?;
        if a["state"].as_str().is_some_and(|s| s != "uploaded") || !is_release_url(&download, RELEASE_DOWNLOAD_PREFIX) {
            return None;
        }
        let size = a["size"].as_u64().filter(|s| *s > 0)?;
        let sha256 = a["digest"].as_str().and_then(sha256_digest);
        Some(SetupAsset { name: name.clone(), url: download.clone(), size, sha256 })
    });
    Ok(ReleaseInfo { tag: tag.to_string(), version, url, installer })
}

/// `sha256:<64 hex digits>` as the API lists an asset's digest.
fn sha256_digest(s: &str) -> Option<[u8; 32]> {
    let hex = s.strip_prefix("sha256:")?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// `stream-to-speaker/<version> (+repo url)` — GitHub requires a UA, and
/// a descriptive one is the polite convention.
pub fn user_agent() -> String {
    format!("stream-to-speaker/{} (+https://github.com/{})", crate::display_version(), REPO)
}

/// One synchronous round-trip to GitHub. Blocks for up to the WinHTTP
/// timeouts (~10-15 s); call it off the UI thread.
pub fn fetch_latest_release() -> Result<ReleaseInfo> {
    fetch_latest_release_with(None)
}

/// `fetch_latest_release` with an optional GitHub token (`Authorization:
/// Bearer`). The app never passes one — the privacy story above depends
/// on the request carrying nothing but a User-Agent — but CI's live test
/// runs from shared runner IPs whose anonymous quota (60/h per IP) is
/// routinely exhausted, so it authenticates with the job's GITHUB_TOKEN.
pub fn fetch_latest_release_with(token: Option<&str>) -> Result<ReleaseInfo> {
    let (status, body) = http_get(API_HOST, API_PATH, &user_agent(), token)?;
    match status {
        200 => parse_latest_release(&body),
        404 => bail!("no release has been published yet"),
        403 | 429 => bail!("GitHub rate limit reached{}", api_message(&body)),
        s => bail!("GitHub API returned HTTP {s}{}", api_message(&body)),
    }
}

/// GitHub error bodies carry a human `message`; surface it if present.
fn api_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["message"].as_str().map(|m| format!(": {m}")))
        .unwrap_or_default()
}

/// HTTPS GET → (status, body). Windows-only by design (see module docs).
#[cfg(windows)]
fn http_get(host: &str, path: &str, user_agent: &str, token: Option<&str>) -> Result<(u16, String)> {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Networking::WinHttp::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn last_error(what: &str) -> anyhow::Error {
        anyhow::anyhow!("{what}: {}", windows::core::Error::from_win32())
    }
    /// Closes the WinHTTP handle on drop, whichever way we leave.
    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: a handle we opened, closed exactly once here.
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    // SAFETY: plain WinHTTP FFI. Every handle is owned by a `Handle` guard,
    // every buffer outlives the call that reads it, and the wide strings
    // are NUL-terminated by `wide`.
    unsafe {
        let ua = wide(user_agent);
        let session = Handle(WinHttpOpen(
            PCWSTR(ua.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return Err(last_error("WinHttpOpen"));
        }
        // resolve, connect, send, receive — milliseconds.
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 10_000, 15_000).context("WinHttpSetTimeouts")?;

        let host_w = wide(host);
        let conn = Handle(WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0));
        if conn.0.is_null() {
            return Err(last_error("WinHttpConnect"));
        }

        let verb = wide("GET");
        let object = wide(path);
        let req = Handle(WinHttpOpenRequest(
            conn.0,
            PCWSTR(verb.as_ptr()),
            PCWSTR(object.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if req.0.is_null() {
            return Err(last_error("WinHttpOpenRequest"));
        }

        let mut header_text = String::from("Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n");
        if let Some(t) = token.filter(|t| !t.is_empty()) {
            header_text.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        let headers = wide(&header_text);
        // Length excludes the terminator (the binding passes the slice length).
        WinHttpAddRequestHeaders(req.0, &headers[..headers.len() - 1], WINHTTP_ADDREQ_FLAG_ADD)
            .context("WinHttpAddRequestHeaders")?;
        WinHttpSendRequest(req.0, None, None, 0, 0, 0).context("WinHttpSendRequest")?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut()).context("WinHttpReceiveResponse")?;

        let mut status: u32 = 0;
        let mut len: u32 = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut len,
            std::ptr::null_mut(),
        )
        .context("WinHttpQueryHeaders(status)")?;

        let mut body: Vec<u8> = Vec::new();
        loop {
            let mut avail: u32 = 0;
            WinHttpQueryDataAvailable(req.0, &mut avail).context("WinHttpQueryDataAvailable")?;
            if avail == 0 {
                break;
            }
            if body.len() + avail as usize > MAX_BODY_BYTES {
                bail!("response larger than {} bytes", MAX_BODY_BYTES);
            }
            let mut chunk = vec![0u8; avail as usize];
            let mut read: u32 = 0;
            WinHttpReadData(req.0, chunk.as_mut_ptr() as *mut c_void, avail, &mut read)
                .context("WinHttpReadData")?;
            if read == 0 {
                break;
            }
            chunk.truncate(read as usize);
            body.extend_from_slice(&chunk);
        }
        Ok((status as u16, String::from_utf8_lossy(&body).into_owned()))
    }
}

#[cfg(not(windows))]
fn http_get(_host: &str, _path: &str, _user_agent: &str, _token: Option<&str>) -> Result<(u16, String)> {
    bail!("update checks are only implemented on Windows (WinHTTP)")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    #[test]
    fn tag_parsing_strips_v_and_rejects_non_versions() {
        assert_eq!(parse_tag_version("v0.1.4").unwrap(), v("0.1.4"));
        assert_eq!(parse_tag_version("V1.2.3").unwrap(), v("1.2.3"));
        assert_eq!(parse_tag_version("1.2.3-rc.1").unwrap(), v("1.2.3-rc.1"));
        // The driver prerelease tags must never be mistaken for the app.
        assert!(parse_tag_version("driver-v1.1.0.204").is_err());
        assert!(parse_tag_version("").is_err());
    }

    #[test]
    fn newer_is_strict_semver() {
        assert!(is_newer(&v("0.1.5"), &v("0.1.4")));
        assert!(is_newer(&v("1.0.0"), &v("0.9.9")));
        assert!(!is_newer(&v("0.1.4"), &v("0.1.4")));
        assert!(!is_newer(&v("0.1.3"), &v("0.1.4")));
        // A prerelease of the next version is not "newer" than it.
        assert!(!is_newer(&v("0.1.5-rc.1"), &v("0.1.5")));
        assert!(is_newer(&v("0.1.5-rc.1"), &v("0.1.4")));
    }

    const SETUP_URL: &str = "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.1.4/StreamToSpeakerSetup-0.1.4.exe";
    const DIGEST: &str = "sha256:1822d8b8c11a6df22d90f4d3b81312aa7b1c3a45a38d6c22407f00ec0ad09a5f";

    #[test]
    fn parses_the_real_api_shape() {
        // The shape of a live `releases/latest` response, trimmed: a
        // release holds the service exe, the versioned Setup and the copy
        // under the stable name, each with its .sha256 sidecar.
        let json = format!(
            r#"{{
          "html_url": "https://github.com/Mihonarium/StreamToSpeaker/releases/tag/v0.1.4",
          "tag_name": "v0.1.4", "name": "v0.1.4", "draft": false, "prerelease": false,
          "assets": [
            {{"name": "stream-to-speaker-0.1.4.exe", "size": 9000, "state": "uploaded",
             "browser_download_url": "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.1.4/stream-to-speaker-0.1.4.exe"}},
            {{"name": "StreamToSpeakerSetup.exe", "size": 5, "state": "uploaded",
             "browser_download_url": "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.1.4/StreamToSpeakerSetup.exe"}},
            {{"name": "StreamToSpeakerSetup-0.1.4.exe.sha256", "size": 99, "state": "uploaded",
             "browser_download_url": "{SETUP_URL}.sha256"}},
            {{"name": "StreamToSpeakerSetup-0.1.4.exe", "size": 12345678, "state": "uploaded", "digest": "{DIGEST}",
             "browser_download_url": "{SETUP_URL}"}}
          ]
        }}"#
        );
        let r = parse_latest_release(&json).unwrap();
        assert_eq!(r.tag, "v0.1.4");
        assert_eq!(r.version, v("0.1.4"));
        assert_eq!(r.url, "https://github.com/Mihonarium/StreamToSpeaker/releases/tag/v0.1.4");
        // Picked by its name, wherever it is in the list.
        let setup = r.installer.expect("the release's Setup");
        assert_eq!((setup.name.as_str(), setup.url.as_str(), setup.size), ("StreamToSpeakerSetup-0.1.4.exe", SETUP_URL, 12345678));
        let digest = setup.sha256.unwrap();
        assert_eq!((digest[0], digest[31]), (0x18, 0x5f));
    }

    #[test]
    fn the_setup_is_the_one_named_for_the_release() {
        assert_eq!(setup_asset_name("v0.2.1"), "StreamToSpeakerSetup-0.2.1.exe");
        let release = |assets: &str| parse_latest_release(&format!(r#"{{"tag_name":"v0.2.1","assets":[{assets}]}}"#)).unwrap().installer;
        let url = "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.1/StreamToSpeakerSetup-0.2.1.exe";
        let asset = |name: &str, url: &str, extra: &str| format!(r#"{{"name":{name:?},"browser_download_url":{url:?},"size":10{extra}}}"#);
        assert!(release(&asset("StreamToSpeakerSetup-0.2.1.exe", url, "")).is_some());
        // Only the stable copy, the test-signed fallback, another version's,
        // or one still uploading: none is this release's Setup.
        for other in [
            asset("StreamToSpeakerSetup.exe", "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.1/StreamToSpeakerSetup.exe", ""),
            asset("StreamToSpeakerSetup-0.2.1-testsigned.exe", "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.1/StreamToSpeakerSetup-0.2.1-testsigned.exe", ""),
            asset("StreamToSpeakerSetup-0.2.0.exe", "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.1/StreamToSpeakerSetup-0.2.0.exe", ""),
            asset("StreamToSpeakerSetup-0.2.1.exe", url, r#","state":"starter""#),
        ] {
            assert_eq!(release(&other), None, "{other}");
        }
        // Whatever address the release lists for it (another release's,
        // another repository's after a rename, another host), the file is
        // asked for at this release's own address; with no size, it isn't
        // taken.
        for u in [
            "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.0/StreamToSpeakerSetup-0.2.1.exe",
            "https://github.com/NewOwner/StreamToSpeaker/releases/download/v0.2.1/StreamToSpeakerSetup-0.2.1.exe",
            "https://evil.example/StreamToSpeakerSetup-0.2.1.exe",
        ] {
            assert_eq!(release(&asset("StreamToSpeakerSetup-0.2.1.exe", u, "")).unwrap().url, url, "{u}");
        }
        assert_eq!(release(&format!(r#"{{"name":"StreamToSpeakerSetup-0.2.1.exe","browser_download_url":{url:?}}}"#)), None);
        assert_eq!(shown_version(" v0.2.1 "), "0.2.1");
        assert_eq!(shown_version("V1.0.0"), "1.0.0");
        // A digest that isn't one is left out; the size still counts.
        for bad in ["sha1:abc", "sha256:12", &format!("sha256:{}", "+1".repeat(32))] {
            let a = release(&asset("StreamToSpeakerSetup-0.2.1.exe", url, &format!(r#","digest":{bad:?}"#))).unwrap();
            assert_eq!(a.sha256, None, "{bad}");
        }
    }

    #[test]
    fn foreign_or_unsafe_urls_are_ignored() {
        for (html, dl) in [
            ("https://github.com/x&calc", "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.0/StreamToSpeakerSetup-0.2.0.exe&calc"),
            ("https://github.com/Mihonarium/StreamToSpeaker/releases/tag/v1\"&calc", "https://evil.example/StreamToSpeakerSetup-0.2.0.exe"),
            ("https://github.com/other/repo/releases/tag/v1", "https://github.com/Mihonarium/StreamToSpeaker/releases/download/../../x"),
        ] {
            let json = format!(
                r#"{{"tag_name":"v0.2.0","html_url":{},"assets":[{{"name":"StreamToSpeakerSetup-0.2.0.exe","size":5,"browser_download_url":{}}}]}}"#,
                serde_json::to_string(html).unwrap(),
                serde_json::to_string(dl).unwrap()
            );
            let r = parse_latest_release(&json).unwrap();
            assert_eq!(r.url, RELEASES_PAGE, "{html}");
            // The listed address is never used: the file is asked for at this
            // release's own address.
            let setup = r.installer.expect("the Setup, by its name");
            assert_eq!(setup.url, "https://github.com/Mihonarium/StreamToSpeaker/releases/download/v0.2.0/StreamToSpeakerSetup-0.2.0.exe", "{dl}");
        }
    }

    #[test]
    fn rejects_prerelease_draft_and_garbage() {
        assert!(parse_latest_release(r#"{"tag_name":"v9.9.9","prerelease":true}"#).is_err());
        assert!(parse_latest_release(r#"{"tag_name":"v9.9.9","draft":true}"#).is_err());
        assert!(parse_latest_release(r#"{"message":"Not Found"}"#).is_err());
        assert!(parse_latest_release("not json").is_err());
        // No assets / no html_url still yields a usable release.
        let r = parse_latest_release(r#"{"tag_name":"v0.2.0"}"#).unwrap();
        assert_eq!(r.url, RELEASES_PAGE);
        assert_eq!(r.installer, None);
    }

    #[test]
    fn banner_respects_skip_and_snooze() {
        let cur = v("0.1.4");
        assert_eq!(banner_candidate(&cur, "v0.1.5", None, None, 1000), Some(v("0.1.5")));
        // Not newer → nothing.
        assert_eq!(banner_candidate(&cur, "v0.1.4", None, None, 1000), None);
        assert_eq!(banner_candidate(&cur, "v0.1.3", None, None, 1000), None);
        // Skipped exactly this tag → nothing; a later one shows again.
        assert_eq!(banner_candidate(&cur, "v0.1.5", Some("v0.1.5"), None, 1000), None);
        assert_eq!(banner_candidate(&cur, "v0.1.6", Some("v0.1.5"), None, 1000), Some(v("0.1.6")));
        // Snoozed until 2000: hidden at 1500, back at 2000.
        assert_eq!(banner_candidate(&cur, "v0.1.5", None, Some(2000), 1500), None);
        assert_eq!(banner_candidate(&cur, "v0.1.5", None, Some(2000), 2000), Some(v("0.1.5")));
        // Garbage cached tag → nothing, never a panic.
        assert_eq!(banner_candidate(&cur, "driver-v1.1.0.204", None, None, 1000), None);
    }

    #[test]
    fn dev_builds_have_no_current_version() {
        if crate::release_version().is_none() {
            assert!(current_version().is_none());
        }
    }

    #[test]
    fn api_message_is_optional() {
        assert_eq!(api_message(r#"{"message":"API rate limit exceeded"}"#), ": API rate limit exceeded");
        assert_eq!(api_message("<html>"), "");
    }

    /// Live round-trip through WinHTTP to GitHub. Ignored by default (needs
    /// Windows + network): `cargo test -- --ignored live_github_fetch`.
    /// Authenticates with `GITHUB_TOKEN` when set (CI passes the job token:
    /// the anonymous per-IP quota on shared runners is often exhausted),
    /// and a rate-limit answer is reported as a skip rather than a failure
    /// — it says nothing about our code and must never block a release
    /// build. Every other error still fails the test.
    #[test]
    #[ignore]
    fn live_github_fetch() {
        let token = std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty());
        let r = match fetch_latest_release_with(token.as_deref()) {
            Ok(r) => r,
            Err(e) if e.to_string().contains("rate limit") => {
                eprintln!("::notice::live_github_fetch skipped: {e} (token present: {})", token.is_some());
                return;
            }
            Err(e) => panic!("fetch latest release: {e:#}"),
        };
        assert!(r.tag.starts_with('v'));
        assert!(r.url.starts_with("https://github.com/"));
    }
}
