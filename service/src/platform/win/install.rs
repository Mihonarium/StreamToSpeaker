//! The app's own folder and the files Repair uses there.

use anyhow::{ensure, Context, Result};
use crate::platform::repair_policy::program_path;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(super) const EXE: &str = "stream-to-speaker.exe";

/// What Repair runs and installs: devcon and the driver package.
pub(super) const REPAIR_FILES: &[&str] = &[
    r"driver\devcon.exe",
    r"driver\StreamToSpeaker.inf",
    r"driver\StreamToSpeaker.sys",
];

/// What installing the driver again runs besides: Install-Driver.ps1 and the
/// functions it loads.
pub(super) const REINSTALL_FILES: &[&str] = &[
    r"driver\devcon.exe",
    r"driver\StreamToSpeaker.inf",
    r"driver\StreamToSpeaker.sys",
    r"scripts\Install-Driver.ps1",
    r"scripts\InstallerFunctions.ps1",
];

// ShellExecute and driver tools take ordinary Win32 paths. Check that stripping
// the extended prefix still opens exactly the object returned by canonicalize.
fn ordinary_path(canonical: &Path) -> Result<PathBuf> {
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
/// folder) is there: Repair and installing the driver again use the files
/// beside the app, wherever the person installed it.
pub(super) fn app_with(files: &[&str]) -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let exe = program_path(&exe, exe.canonicalize(), ordinary_path)?;
    let app = exe.parent().context("The app's program is in no folder")?.to_path_buf();
    for name in files {
        ensure!(app.join(name).is_file(), "{name} is missing from {}", app.display());
    }
    Ok(app)
}

fn registry_string(key: &str, name: &str) -> std::io::Result<Option<String>> {
    use std::io::{Error, ErrorKind};
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    };
    let key: Vec<_> = key.encode_utf16().chain(Some(0)).collect();
    let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let query = |data, size: &mut u32| {
        // SAFETY: both strings are terminated. A null buffer queries the size,
        // otherwise size is the buffer capacity in bytes.
        unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                std::ptr::null_mut(),
                data,
                size,
            )
        }
    };
    let mut size = 0;
    match query(std::ptr::null_mut(), &mut size) {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
        ERROR_SUCCESS => {}
        rc => return Err(Error::from_raw_os_error(rc as i32)),
    }
    let mut value = vec![0u16; (size as usize).div_ceil(2)];
    let rc = query(value.as_mut_ptr().cast(), &mut size);
    if rc != ERROR_SUCCESS {
        return Err(Error::from_raw_os_error(rc as i32));
    }
    let units = &value[..size as usize / 2];
    String::from_utf16(units.strip_suffix(&[0]).unwrap_or(units))
        .map(Some)
        .map_err(|e| Error::new(ErrorKind::InvalidData, e))
}

/// Setup's uninstall entry for the app.
const UNINSTALL: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{8A6C7F92-3E1B-4A2B-9F1C-77F1B6B2A6E0}_is1";

/// The folder Setup recorded for the app (`InstallLocation` of its uninstall
/// entry), as Setup wrote it, when `app` is that folder.
fn recorded_as(app: &Path) -> Result<Option<PathBuf>> {
    let Some(dir) = registry_string(UNINSTALL, "InstallLocation")? else { return Ok(None) };
    let dir = PathBuf::from(dir);
    Ok(program_path(&dir, dir.canonicalize(), ordinary_path).is_ok_and(|p| p == app).then_some(dir))
}

/// A registered installation can report exactly which files went missing.
/// Copies without an uninstall entry offer these actions when their tools exist.
pub(super) fn available_app(files: &[&str]) -> Result<PathBuf> {
    app_with(files).or_else(|err| {
        let app = app_with(&[])?;
        if recorded_as(&app)?.is_some() { return Ok(app); }
        Err(err)
    })
}

/// The folder Setup recorded for the app, when this program runs from it:
/// the folder an update in place goes to, wherever the person installed
/// the app, and spelled as Setup recorded it.
pub(crate) fn running_install_dir() -> Result<PathBuf> {
    recorded_as(&app_with(&[])?)?.context("This program isn't in the folder Setup recorded for the app")
}

/// The checked files, each held open so that it can be read and not changed
/// until what runs them has ended.
pub(super) struct CheckedFiles {
    files: BTreeMap<String, File>,
}

impl CheckedFiles {
    pub(super) fn has(&self, relative: &str) -> bool {
        self.files.contains_key(&relative.to_ascii_lowercase())
    }
}

fn check_record(
    app: &Path,
    record: Option<&str>,
    required: &[&str],
) -> Result<CheckedFiles, crate::platform::install_hashes::Failure> {
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let files = crate::platform::install_hashes::verify(record, required, |relative| {
        OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(app.join(relative))
    })?;
    Ok(CheckedFiles { files })
}

pub(super) fn checked_files(
    app: &Path,
    required: &[&str],
    log: &mut File,
) -> Result<CheckedFiles, i32> {
    use crate::platform::install_hashes::Failure;
    let checked = match registry_string(r"SOFTWARE\StreamToSpeaker\Setup", "FileHashes") {
        Ok(record) => check_record(app, record.as_deref(), required),
        Err(e) => Err(Failure::Files(vec![format!(
            "Could not read Setup's file hashes: {e}"
        )])),
    };
    checked.map_err(|e| {
        match &e {
            Failure::NoRecord => {
                let _ = writeln!(log, "Setup has no file hash record.");
            }
            Failure::Files(problems) => {
                for problem in problems {
                    let _ = writeln!(log, "{problem}");
                }
            }
        }
        e.exit_code()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_files_stay_readable_and_cannot_be_changed_until_the_guard_drops() {
        let app = std::env::temp_dir().join(format!("sts-hashes-{:032x}", rand::random::<u128>()));
        let dir = app.join("scripts");
        std::fs::create_dir_all(&dir).unwrap();
        let relative = r"scripts\sample.ps1";
        let file = app.join(relative);
        std::fs::write(&file, b"abc").unwrap();
        let record =
            format!("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad {relative}");
        let writer = OpenOptions::new().write(true).open(&file).unwrap();
        assert!(check_record(&app, Some(&record), &[relative]).is_err());
        drop(writer);

        let guard = check_record(&app, Some(&record), &[relative]).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"abc");
        assert!(OpenOptions::new().write(true).open(&file).is_err());
        assert!(std::fs::rename(&file, dir.join("renamed")).is_err());
        assert!(std::fs::remove_file(&file).is_err());
        drop(guard);
        std::fs::write(&file, b"restored").unwrap();
        std::fs::remove_dir_all(app).unwrap();
    }
}
