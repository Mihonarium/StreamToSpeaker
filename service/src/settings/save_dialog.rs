//! Windows' Save dialog for the problem report.
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use windows::{
    core::{w, GUID, HSTRING, PCWSTR, Result},
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED},
        UI::Shell::{Common::COMDLG_FILTERSPEC, FileSaveDialog, IFileSaveDialog, IShellItem, FOLDERID_Documents,
            FOS_FORCEFILESYSTEM, KF_FLAG_DEFAULT, SHCreateItemInKnownFolder, SIGDN_FILESYSPATH},
    },
};

pub(super) fn choose(owner: isize, title: &str, suggested: &str) -> Result<Option<PathBuf>> {
    let owner = HWND(owner as *mut _);
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) { unsafe { CoUninitialize() }; }
    }
    let _apartment = Apartment;
    // The dialog and its result live inside this COM apartment. Windows owns
    // the returned display name until we release it with CoTaskMemFree.
    unsafe {
        let dialog: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetClientGuid(&GUID::from_u128(0xcabe81b0_dfa2_4389_bfae_4096da26b001))?;
        dialog.SetTitle(&HSTRING::from(title))?;
        dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM)?;
        dialog.SetFileName(&HSTRING::from(suggested))?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: w!("*.txt"), pszSpec: w!("*.txt") }])?;
        dialog.SetDefaultExtension(w!("txt"))?;
        if let Ok(folder) = SHCreateItemInKnownFolder::<_, IShellItem>(&FOLDERID_Documents, KF_FLAG_DEFAULT, PCWSTR::null()) {
            dialog.SetDefaultFolder(&folder)?;
        }
        if let Err(e) = dialog.Show(owner) {
            if e.code() == ERROR_CANCELLED.to_hresult() { return Ok(None); }
            return Err(e);
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(path))
    }
}
