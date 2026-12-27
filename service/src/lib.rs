//! The `stream_to_speaker` library crate.
//!
//! The binary `stream-to-speaker` wires these modules together; the library
//! split exists so unit tests can exercise individual pieces (the silence
//! detector in particular) without booting the whole service.

pub mod airplay;
pub mod sendspin;
pub mod sendspin_app;
pub mod app;
pub mod audio_loop;
pub mod delay;
pub mod audio_source;
pub mod equalizer;
pub mod silence;
pub mod http_server;
pub mod remote;
pub mod sonos;
pub mod ssdp;
pub mod upnp;
pub mod gena;
mod device_http;
pub mod stream_profile;
#[cfg(test)]
mod fake_renderer;
pub mod volume_sync;
pub mod sine_source;
pub mod qpc;
pub(crate) mod pro_audio;
pub mod picker;
pub mod user_config;
pub mod folders;
pub mod settings_file;
pub mod lenient_json;
pub mod secret_store;
pub mod update_check;
pub mod update_install;
pub mod stream_gate;
pub mod web_access;
pub mod ui;
pub mod surface;
pub mod shell;
pub mod fonts;
pub mod manual_speakers;
pub mod discovery_net;
pub mod diagnostics;
pub mod autostart;
pub mod single_instance;
pub mod watcher;
pub mod now_playing;
#[cfg(windows)]
pub mod wasapi_source;
#[cfg(any(windows, test))]
mod wasapi_mix;

#[cfg(any(windows, test))]
#[path = "ioctl_source/removal.rs"]
mod driver_removal;
#[cfg(windows)]
pub mod ioctl_source;

#[cfg(windows)]
pub mod endpoint_name;
pub mod latest;
pub mod engine;
pub mod model;
pub mod platform;
pub mod settings;

/// Whether `url` is something we're willing to hand to the shell: an
/// absolute http(s) URL made only of letters, digits and `-._~/:%[]@`,
/// which may end in one `#` and the name of a place on the page, made of
/// the same characters. That excludes whitespace, quotes, control
/// characters and shell metacharacters (`&`, `|`, `^`, `<`, `>`); nothing
/// we open needs a query string.
pub fn is_openable_url(url: &str) -> bool {
    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if let Some(r) = url.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let plain = |part: &str| part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~/:%[]@".contains(&b));
    let (address, place) = rest.split_once('#').unwrap_or((rest, ""));
    !address.is_empty() && !address.starts_with('/') && rest.len() < 2048 && plain(address) && plain(place)
}

/// Open `url` in the default browser via `ShellExecuteW` — no command
/// interpreter involved. Refuses anything [`is_openable_url`] rejects.
/// Errors never quote the URL: some carry a key (the web UI's link).
#[cfg(windows)]
pub fn open_url(url: &str) -> std::io::Result<()> {
    if !is_openable_url(url) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to open an address with characters the shell could misread",
        ));
    }
    shell_open(std::ffi::OsStr::new(url))
}

#[cfg(windows)]
pub(crate) fn shell_open(target: &std::ffi::OsStr) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let verb = wide("open");
    let file: Vec<u16> = target.encode_wide().chain(Some(0)).collect();
    // ShellExecute may hand off to shell extensions that need COM; the
    // documented requirement is an apartment-threaded apartment. S_OK /
    // S_FALSE (already initialised as STA) both need a matching
    // CoUninitialize; a thread already in the MTA just proceeds.
    // SAFETY: plain COM initialisation for this thread.
    let hr = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if hr >= 0 {
        // SAFETY: balances the successful CoInitializeEx above.
        unsafe { CoUninitialize() };
    }
    // Values above 32 mean success.
    if rc as usize > 32 {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("ShellExecuteW failed ({})", rc as usize),
        ))
    }
}

#[cfg(test)]
mod url_tests {
    use super::is_openable_url;

    #[test]
    fn openable_urls() {
        assert!(is_openable_url("https://github.com/Mihonarium/StreamToSpeaker/releases/tag/v0.1.4"));
        assert!(is_openable_url("http://192.168.1.10:5901/"));
        assert!(is_openable_url("http://[fe80::1]:5901/"));
        // A place on a page.
        assert!(is_openable_url("https://github.com/Mihonarium/StreamToSpeaker/blob/main/TECHNICAL.md#http-api"));
        for bad in [
            "https://github.com/x#a#b",
            "https://github.com/x#a&calc",
            "https://github.com/x#a\"calc",
            "https://github.com/x#a calc",
            "https://#a",
            "https://github.com/x&calc",
            "https://github.com/x|calc",
            "https://github.com/x^&calc",
            "https://github.com/x\"calc",
            "https://github.com/x calc",
            "file:///C:/Windows/System32/calc.exe",
            "calc.exe",
            "https://",
            "https:///x",
            "javascript:alert(1)",
        ] {
            assert!(!is_openable_url(bad), "{bad}");
        }
    }
}

/// User-facing product name (shown in CLI help, web status page, etc).
/// Internal Rust crate name stays `stream_to_speaker` for code stability.
pub const PRODUCT_NAME: &str = "Stream To Speaker";
/// Short slug used in the user agent sent to speakers (a manually added
/// speaker's probe, the Sendspin client). A fixed token, not the release
/// version: speakers have seen this one.
pub const PRODUCT_UA: &str = "stream-to-speaker/0.1";

/// Release version CI bakes in on tag builds (`STS_RELEASE_VERSION` = the
/// git tag minus its `v`, see build.yml). Unset for local/dev builds.
const RELEASE_VERSION_ENV: Option<&str> = option_env!("STS_RELEASE_VERSION");

/// The release this exe was built for, or `None` for a dev build. The crate
/// version (`CARGO_PKG_VERSION`) tracks the release tag (a release bumps
/// it, and CI stamps the tag into it on tag builds), but only a tag build
/// is a release: anything compared against GitHub must use this.
pub fn release_version() -> Option<&'static str> {
    RELEASE_VERSION_ENV.filter(|s| !s.trim().is_empty())
}

/// Version to show people: the release tag on release builds, else the
/// crate version (dev builds).
pub fn display_version() -> &'static str {
    release_version().unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// The commit this exe was built from, where the build said so (CI builds:
/// GitHub sets `GITHUB_SHA` for every step). For crash records, so that a
/// report leads to the code.
pub fn build_commit() -> Option<&'static str> {
    option_env!("GITHUB_SHA").filter(|s| !s.trim().is_empty())
}

/// Wire format: only L16 PCM, 44.1 kHz, stereo in v1.
pub const WIRE_SAMPLE_RATE: u32 = 44_100;
/// Channels on the wire (stereo).
pub const WIRE_CHANNELS: u16 = 2;
/// Bits per sample on the wire.
pub const WIRE_BITS_PER_SAMPLE: u16 = 16;

/// Bytes per sample frame on the wire (= 4 for L16 stereo).
pub const WIRE_BYTES_PER_FRAME: usize =
    (WIRE_CHANNELS as usize) * (WIRE_BITS_PER_SAMPLE as usize / 8);

/// Per-user log directory (`%LOCALAPPDATA%\StreamToSpeaker`, see
/// [`folders`]). Created if missing. `None` when there is no local folder
/// (off Windows without `LOCALAPPDATA`). Used by `main.rs` to seed the
/// file logger and by the GUI Help menu's "Open log folder" item.
pub fn log_dir() -> Option<std::path::PathBuf> {
    let dir = folders::local_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}
