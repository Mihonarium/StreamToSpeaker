//! The app's own folder and the files Repair uses there.

use anyhow::{ensure, Context, Result};
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

pub(super) const EXE: &str = "stream-to-speaker.exe";

/// What Repair runs and installs: devcon and the driver package.
pub(super) const REPAIR_FILES: &[&str] = &[
    r"driver\devcon.exe",
    r"driver\StreamToSpeaker.inf",
    r"driver\StreamToSpeaker.sys",
];

// ShellExecute and driver tools take ordinary Win32 paths. Check that stripping
// the extended prefix still opens exactly the object returned by canonicalize.
fn resolved(path: &Path) -> Result<PathBuf> {
    let canonical = path.canonicalize()?;
    let mut name: Vec<_> = canonical.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: name is terminated and its capacity in UTF-16 units includes that terminator.
    let hr =
        unsafe { windows_sys::Win32::UI::Shell::PathCchStripPrefix(name.as_mut_ptr(), name.len()) };
    ensure!(
        hr >= 0,
        "Cannot convert the installed path (HRESULT {hr:#x})"
    );
    let end = name
        .iter()
        .position(|c| *c == 0)
        .context("Unterminated Windows path")?;
    let dos = PathBuf::from(OsString::from_wide(&name[..end]));
    ensure!(
        dos.is_absolute() && dos.canonicalize()? == canonical,
        "Ambiguous Windows install path"
    );
    Ok(dos)
}

/// The folder this program is in, when each of `files` (paths in that
/// folder) is there: Repair uses the files beside the app, wherever the
/// person installed it. A file that is missing keeps it from being
/// offered.
pub(super) fn app_with(files: &[&str]) -> Result<PathBuf> {
    let exe = resolved(&std::env::current_exe()?)?;
    let app = exe.parent().context("The app's program is in no folder")?.to_path_buf();
    for name in files {
        ensure!(app.join(name).is_file(), "{name} is missing from {}", app.display());
    }
    Ok(app)
}
