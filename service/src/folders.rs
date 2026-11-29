//! The folders the app writes to, in the person's profile:
//!
//! - `%APPDATA%\StreamToSpeaker\config.json` (roaming): the settings,
//!   pairings and identities (see `user_config`). Every version reads
//!   exactly this path.
//! - `%LOCALAPPDATA%\StreamToSpeaker\` (this PC only): the log and
//!   `startup.txt`.
//!
//! Each base folder is the environment variable when it holds an absolute
//! path (tests, and people who redirect it, rely on that), else the folder
//! Windows reports, else the variable as it is.
//!
//! Earlier versions let the window's framework keep what the window
//! remembered (open sections, the zoom set with Ctrl+Plus) on disk: in
//! `window-state.ron` beside the log, and before that in folders of its own
//! named after a window's title, `%APPDATA%\Stream To Speaker\data\app.ron`
//! and, in the first builds of the current windows, `%APPDATA%\Stream To
//! Speaker (background)\data\app.ron` (after the hidden window that holds
//! the others). The current windows keep nothing there: their state lives
//! in the app and in `config.json`. [`remove_old_window_state`] removes
//! those files, and the folders they leave empty.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The app's folder inside each base folder.
pub const APP_FOLDER: &str = "StreamToSpeaker";

/// What earlier versions' window remembered, in the local folder.
pub const WINDOW_STATE_FILE: &str = "window-state.ron";

/// The folders earlier versions' window framework created in the roaming
/// base folder (named after a window's title), the newer first, and their
/// file.
const OLD_WINDOW_FOLDERS: [&str; 2] = ["Stream To Speaker (background)", "Stream To Speaker"];
const OLD_WINDOW_DATA: &str = "data";
const OLD_WINDOW_FILE: &str = "app.ron";

/// A base folder from its environment variable `var` and Windows' answer
/// `known` (asked only when needed): the variable when it holds an
/// absolute path; else Windows' folder; else the variable as it is (empty
/// or relative, which is what earlier versions used).
fn base_folder(var: Option<OsString>, known: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    match var {
        Some(v) if Path::new(&v).is_absolute() => Some(PathBuf::from(v)),
        other => known().filter(|p| p.is_absolute()).or_else(|| other.map(PathBuf::from)),
    }
}

/// The roaming profile folder (`%APPDATA%`).
pub fn roaming_base() -> Option<PathBuf> {
    base_folder(std::env::var_os("APPDATA"), || known_folder(KnownFolder::Roaming))
}

/// The roaming profile folder as Windows reports it, whatever `APPDATA`
/// says: where the window's framework kept its state in earlier versions.
pub fn known_roaming() -> Option<PathBuf> {
    known_folder(KnownFolder::Roaming).filter(|p| p.is_absolute())
}

/// The local profile folder (`%LOCALAPPDATA%`).
pub fn local_base() -> Option<PathBuf> {
    base_folder(std::env::var_os("LOCALAPPDATA"), || known_folder(KnownFolder::Local))
}

/// The folder `config.json` lives in. Off Windows (tests, checks) with no
/// `APPDATA`: `$XDG_CONFIG_HOME/stream-to-speaker` or
/// `$HOME/.config/stream-to-speaker`.
pub fn settings_dir() -> Option<PathBuf> {
    if let Some(base) = roaming_base() {
        return Some(base.join(APP_FOLDER));
    }
    if let Some(p) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(p).join("stream-to-speaker"));
    }
    std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config").join("stream-to-speaker"))
}

/// The local folder: the log, `startup.txt`, the window's state. Not
/// created here.
pub fn local_dir() -> Option<PathBuf> {
    local_base().map(|b| b.join(APP_FOLDER))
}

/// Where earlier versions kept what the window remembered: the local
/// folder, or the settings folder when there was no local one.
pub fn old_window_state_file() -> Option<PathBuf> {
    local_dir().or_else(settings_dir).map(|d| d.join(WINDOW_STATE_FILE))
}

/// Read only the zoom from eframe's former key-value store. Its "egui"
/// entry is itself RON. Prefer the most recent location and skip links.
pub fn old_window_zoom(local_file: &Path, roaming: &[PathBuf]) -> Option<f32> {
    #[derive(serde::Deserialize)]
    struct Memory { options: Options }
    #[derive(serde::Deserialize)]
    struct Options { zoom_factor: f32 }

    let read = |file: &Path| -> Option<f32> {
        if !std::fs::symlink_metadata(file).ok()?.file_type().is_file() {
            return None;
        }
        let store: std::collections::HashMap<String, String> = ron::de::from_reader(std::fs::File::open(file).ok()?).ok()?;
        let zoom = ron::from_str::<Memory>(store.get("egui")?).ok()?.options.zoom_factor;
        (0.2..=5.0).contains(&zoom).then_some(zoom)
    };
    if let Some(zoom) = local_file.parent().filter(|dir| is_real_folder_at(dir)).and_then(|_| read(local_file)) {
        return Some(zoom);
    }
    for base in roaming {
        for name in OLD_WINDOW_FOLDERS {
            let folder = base.join(name);
            let data = folder.join(OLD_WINDOW_DATA);
            if is_real_folder_at(&folder) && is_real_folder_at(&data) {
                if let Some(zoom) = read(&data.join(OLD_WINDOW_FILE)) {
                    return Some(zoom);
                }
            }
        }
    }
    None
}

/// Remove what earlier versions let the window's framework keep: `app.ron`
/// in its folders under `roaming` (then `data` and the folder, each only if
/// that leaves it empty), and `local_file`, their `window-state.ron` beside
/// the log (its folder stays: the log is there). Only plain files are
/// removed, never anything through a link or a junction, nothing
/// recursively and nothing else. Every step is best effort: a failure is
/// logged and the rest goes on. The files removed are returned.
///
/// An older version started afterwards makes its file again; the next start
/// of this version removes it again.
pub fn remove_old_window_state(roaming: &Path, local_file: &Path) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    for name in OLD_WINDOW_FOLDERS {
        let old_folder = roaming.join(name);
        // A link or junction on the way leads somewhere else: leave it all.
        if !is_real_folder_at(&old_folder) {
            continue;
        }
        let data = old_folder.join(OLD_WINDOW_DATA);
        if is_real_folder_at(&data) {
            let file = data.join(OLD_WINDOW_FILE);
            if remove_plain_file(&file) {
                removed.push(file);
            }
            remove_if_empty(&data);
        }
        remove_if_empty(&old_folder);
    }
    if remove_plain_file(local_file) {
        removed.push(local_file.to_path_buf());
    }
    removed
}

/// Remove `file` if it is a plain file (not a link): whether it went.
fn remove_plain_file(file: &Path) -> bool {
    match std::fs::symlink_metadata(file) {
        Ok(meta) if meta.file_type().is_file() => match std::fs::remove_file(file) {
            Ok(()) => {
                log::info!("window state: removed {}, which earlier versions kept", file.display());
                true
            }
            Err(e) => {
                log::info!("window state: couldn't remove {} ({e})", file.display());
                false
            }
        },
        _ => false,
    }
}

/// Remove `folder`, a real folder, if it is empty: `remove_dir` itself
/// refuses a folder with anything in it.
fn remove_if_empty(folder: &Path) {
    match std::fs::remove_dir(folder) {
        Ok(()) => log::info!("window state: removed the empty folder {}", folder.display()),
        Err(e) => log::debug!("window state: kept {} ({e})", folder.display()),
    }
}

/// Whether `path` is a real folder: no link, junction or other reparse
/// point (the last component; callers check each one on the way).
fn is_real_folder_at(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| is_real_folder(&m))
}

fn is_real_folder(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.file_type().is_dir()
}

#[derive(Clone, Copy)]
enum KnownFolder {
    Roaming,
    Local,
}

/// The folder Windows reports for `which` (`SHGetKnownFolderPath`);
/// `None` off Windows or when Windows has none.
#[cfg(windows)]
fn known_folder(which: KnownFolder) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_LocalAppData, FOLDERID_RoamingAppData, SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY,
    };
    let id = match which {
        KnownFolder::Roaming => &FOLDERID_RoamingAppData,
        KnownFolder::Local => &FOLDERID_LocalAppData,
    };
    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: `id` points to a GUID that outlives the call; `raw` receives
    // a string Windows allocates, freed below on every path (freeing a
    // null pointer is allowed).
    let hr = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as u32, std::ptr::null_mut(), &mut raw) };
    let path = if hr >= 0 && !raw.is_null() {
        // SAFETY: on success `raw` is a NUL-terminated wide string.
        let len = (0..).take_while(|&i| unsafe { *raw.add(i) } != 0).count();
        // SAFETY: `len` units before the terminator are readable.
        let wide = unsafe { std::slice::from_raw_parts(raw, len) };
        Some(PathBuf::from(OsString::from_wide(wide)))
    } else {
        None
    };
    // SAFETY: `raw` came from SHGetKnownFolderPath (or is null).
    unsafe { CoTaskMemFree(raw as *const _) };
    path
}

#[cfg(not(windows))]
fn known_folder(_: KnownFolder) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(p: &str) -> PathBuf {
        std::env::temp_dir().join(p)
    }

    #[test]
    fn an_absolute_variable_wins_and_windows_is_not_asked() {
        let var = abs("profile").into_os_string();
        let got = base_folder(Some(var.clone()), || panic!("asked Windows"));
        assert_eq!(got, Some(PathBuf::from(var)));
    }

    #[test]
    fn a_missing_empty_or_relative_variable_asks_windows() {
        let windows = abs("from-windows");
        for var in [None, Some(OsString::new()), Some(OsString::from("relative\\AppData"))] {
            assert_eq!(base_folder(var.clone(), || Some(windows.clone())), Some(windows.clone()), "{var:?}");
        }
    }

    #[test]
    fn without_an_answer_from_windows_the_variable_is_used_as_before() {
        assert_eq!(base_folder(None, || None), None);
        assert_eq!(base_folder(Some("".into()), || None), Some(PathBuf::new()));
        assert_eq!(base_folder(Some("rel".into()), || None), Some(PathBuf::from("rel")));
        // A relative answer is no answer.
        assert_eq!(base_folder(Some("rel".into()), || Some("also-rel".into())), Some(PathBuf::from("rel")));
    }

    /// A scratch profile: `<tmp>/<tag>/Roaming`, and `window-state.ron`
    /// beside the log under `<tmp>/<tag>/Local`.
    struct Profile {
        root: PathBuf,
    }

    impl Profile {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("sts-folders-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("Roaming")).unwrap();
            Self { root }
        }
        fn roaming(&self) -> PathBuf {
            self.root.join("Roaming")
        }
        fn old_folder(&self) -> PathBuf {
            self.roaming().join("Stream To Speaker")
        }
        /// The folder the first builds of the current windows left, named
        /// after the hidden window that holds the others.
        fn background_folder(&self) -> PathBuf {
            self.roaming().join("Stream To Speaker (background)")
        }
        fn old_file(&self) -> PathBuf {
            self.old_folder().join("data").join("app.ron")
        }
        fn local_file(&self) -> PathBuf {
            self.root.join("Local").join(APP_FOLDER).join(WINDOW_STATE_FILE)
        }
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }






    #[test]
    fn nothing_there_changes_nothing() {
        let p = Profile::new("nothing");
        assert_eq!(remove(&p), Vec::<PathBuf>::new());
        assert!(!p.root.join("Local").exists(), "no folder made for nothing");
        // Empty folders an older version left behind are removed.
        std::fs::create_dir_all(p.old_folder().join("data")).unwrap();
        std::fs::create_dir_all(p.background_folder().join("data")).unwrap();
        assert_eq!(remove(&p), Vec::<PathBuf>::new());
        assert!(!p.old_folder().exists() && !p.background_folder().exists());
    }



    /// Where this version looks for what earlier versions left: `app.ron` in
    /// both old roaming folders, `window-state.ron` beside the log.
    fn remove(p: &Profile) -> Vec<PathBuf> {
        remove_old_window_state(&p.roaming(), &p.local_file())
    }

    fn write(file: &Path, body: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }

    #[test]
    fn zoom_is_read_from_the_newest_valid_egui_store() {
        let p = Profile::new("zoom");
        let bases = [p.roaming()];
        write(&p.old_file(), r#"{"egui":"(options:(zoom_factor:1.3),data:())"}"#);
        write(&p.local_file(), r#"{"egui":"(options:(zoom_factor:0.0))"}"#);
        assert_eq!(old_window_zoom(&p.local_file(), &bases), Some(1.3));
        write(&p.local_file(), r#"{"window":"()", "egui":"(options:(zoom_factor:1.5))"}"#);
        assert_eq!(old_window_zoom(&p.local_file(), &bases), Some(1.5));
    }

    #[test]
    fn what_earlier_versions_kept_for_the_window_is_removed_with_its_folders() {
        let p = Profile::new("removed");
        let older = p.old_file();
        let newer = p.background_folder().join("data").join("app.ron");
        write(&older, "(window: (inner_size_points: Some((800.0, 600.0))))");
        write(&newer, "(zoom: 1.25)");
        write(&p.local_file(), "(zoom: 1.5)");
        let mut removed = remove(&p);
        removed.sort();
        let mut expected = vec![older, newer, p.local_file()];
        expected.sort();
        assert_eq!(removed, expected);
        assert!(!p.old_folder().exists() && !p.background_folder().exists(), "the stray folders are gone");
        assert!(p.roaming().exists(), "the roaming folder itself stays");
        assert!(p.local_file().parent().unwrap().exists(), "the folder beside the log stays");
        // The next start finds nothing.
        assert_eq!(remove(&p), Vec::<PathBuf>::new());
    }

    #[test]
    fn anything_else_in_those_folders_stays() {
        let p = Profile::new("others-stay");
        write(&p.old_file(), "old");
        write(&p.old_file().with_file_name("notes.txt"), "mine");
        write(&p.local_file().with_file_name("stream-to-speaker.log"), "the log");
        assert_eq!(remove(&p), vec![p.old_file()]);
        assert_eq!(std::fs::read_to_string(p.old_file().with_file_name("notes.txt")).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(p.local_file().with_file_name("stream-to-speaker.log")).unwrap(), "the log");
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_removed_through_a_link() {
        let p = Profile::new("remove-links");
        let elsewhere = p.root.join("elsewhere");
        write(&elsewhere.join("data").join("app.ron"), "theirs");
        std::os::unix::fs::symlink(&elsewhere, p.background_folder()).unwrap();
        std::fs::create_dir_all(p.local_file().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("data").join("app.ron"), p.local_file()).unwrap();
        assert_eq!(remove(&p), Vec::<PathBuf>::new());
        assert_eq!(std::fs::read_to_string(elsewhere.join("data").join("app.ron")).unwrap(), "theirs");
        assert!(std::fs::symlink_metadata(p.background_folder()).unwrap().file_type().is_symlink());
    }

}
