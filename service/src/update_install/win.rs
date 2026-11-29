//! This PC's side of updating in place: WinHTTP for the requests,
//! WinVerifyTrust for the signature, a folder only this account can
//! change, and CreateProcess for Setup.

use std::ffi::{c_void, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, LocalFree, HANDLE};

use super::{Publisher, Reply, RunningSetup, System, Transport, Trust, Verdict};

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn last_os_error() -> String {
    message_words(&io::Error::last_os_error().to_string())
}

/// Windows' words for a WinHTTP error (they are in winhttp.dll, not in
/// the system's messages), without the full stop.
fn winhttp_words(code: u32) -> String {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        FormatMessageW, FORMAT_MESSAGE_FROM_HMODULE, FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    let module = wide_str("winhttp.dll");
    let mut buf = [0u16; 512];
    // SAFETY: the buffer's length in UTF-16 units is passed with it; a null
    // module handle makes FormatMessageW use the system's messages only.
    let n = unsafe {
        let h = GetModuleHandleW(module.as_ptr());
        FormatMessageW(
            FORMAT_MESSAGE_FROM_HMODULE | FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
            h as *const c_void,
            code,
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            null(),
        )
    };
    let text = String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())]);
    let text = message_words(&text);
    if text.is_empty() {
        format!("error {code}")
    } else {
        text
    }
}

fn message_words(message: &str) -> String {
    let joined = message.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.trim_end_matches('.').trim_end().chars().take(200).collect()
}

/// A failed WinHTTP call, in Windows' words.
fn http_error(e: windows::core::Error) -> String {
    let hr = e.code().0 as u32;
    // HRESULT_FROM_WIN32 carries the WinHTTP code in its low word.
    winhttp_words(if hr & 0xFFFF_0000 == 0x8007_0000 { hr & 0xFFFF } else { hr })
}

fn last_http_error() -> String {
    // SAFETY: reads this thread's last error.
    winhttp_words(unsafe { GetLastError() })
}

// -------------------------------------------------------------------------
// HTTPS
// -------------------------------------------------------------------------

/// Requests through WinHTTP, the system's HTTPS stack: Windows' trusted
/// certificates, proxy settings and TLS policy apply.
#[derive(Default)]
pub(super) struct WinHttp {
    token: Option<String>,
}

impl WinHttp {
    fn headers(&self, host: &str, accept: &str) -> Vec<u16> {
        let mut headers = format!("Accept: {accept}\r\n");
        if host == crate::update_check::API_HOST {
            if let Some(token) = &self.token {
                headers.push_str(&format!("Authorization: Bearer {token}\r\n"));
            }
            headers.push_str("X-GitHub-Api-Version: 2022-11-28\r\n");
        }
        headers.encode_utf16().collect()
    }
}

/// A WinHTTP handle, closed on drop.
struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a handle this module opened, closed once.
            unsafe {
                let _ = windows::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// An answer and the handles it is read through (the request closes
/// first).
struct Answer {
    request: Handle,
    _connect: Handle,
    _session: Handle,
    status: u16,
}

impl Transport for WinHttp {
    fn get(&self, url: &url::Url, accept: &str) -> Result<Box<dyn Reply>, String> {
        use windows::core::PCWSTR;
        use windows::Win32::Networking::WinHttp::*;
        let host = url.host_str().ok_or_else(|| "an address without a host".to_string())?;
        let mut object = url.path().to_string();
        if let Some(q) = url.query() {
            object.push('?');
            object.push_str(q);
        }
        let agent = wide_str(&crate::update_check::user_agent());
        let host_w = wide_str(host);
        let verb = wide_str("GET");
        let object_w = wide_str(&object);
        let headers = self.headers(host, accept);
        // SAFETY: plain WinHTTP calls. Every handle is owned by a `Handle`
        // and closed once; the strings are NUL-terminated and outlive the
        // calls that read them; the status is written into a u32 of the
        // size passed.
        unsafe {
            let session = Handle(WinHttpOpen(PCWSTR(agent.as_ptr()), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0));
            if session.0.is_null() {
                return Err(last_http_error());
            }
            // Resolving, connecting and sending: 15 s each; each wait for
            // more of the answer: 30 s.
            WinHttpSetTimeouts(session.0, 15_000, 15_000, 15_000, 30_000).map_err(http_error)?;
            let connect = Handle(WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0));
            if connect.0.is_null() {
                return Err(last_http_error());
            }
            let request = Handle(WinHttpOpenRequest(
                connect.0,
                PCWSTR(verb.as_ptr()),
                PCWSTR(object_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                null(),
                WINHTTP_FLAG_SECURE,
            ));
            if request.0.is_null() {
                return Err(last_http_error());
            }
            // Redirects are followed by the caller, which checks every
            // address first.
            let off = WINHTTP_DISABLE_REDIRECTS.to_ne_bytes();
            WinHttpSetOption(Some(request.0 as *const c_void), WINHTTP_OPTION_DISABLE_FEATURE, Some(off.as_slice())).map_err(http_error)?;
            WinHttpAddRequestHeaders(request.0, &headers, WINHTTP_ADDREQ_FLAG_ADD).map_err(http_error)?;
            WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(http_error)?;
            WinHttpReceiveResponse(request.0, null_mut()).map_err(http_error)?;
            let mut status: u32 = 0;
            let mut len = std::mem::size_of::<u32>() as u32;
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&mut status as *mut u32).cast()),
                &mut len,
                null_mut(),
            )
            .map_err(http_error)?;
            Ok(Box::new(Answer { request, _connect: connect, _session: session, status: status as u16 }))
        }
    }
}

impl Reply for Answer {
    fn status(&self) -> u16 {
        self.status
    }

    fn header(&self, name: &str) -> Option<String> {
        use windows::core::PCWSTR;
        use windows::Win32::Networking::WinHttp::{WinHttpQueryHeaders, WINHTTP_QUERY_CUSTOM};
        let name = wide_str(name);
        let mut len: u32 = 0;
        // SAFETY: the first call only reports the size the value needs (in
        // bytes); the second writes at most the buffer's size in bytes.
        unsafe {
            if WinHttpQueryHeaders(self.request.0, WINHTTP_QUERY_CUSTOM, PCWSTR(name.as_ptr()), None, &mut len, null_mut()).is_ok() || len == 0 {
                return None;
            }
            let mut buf = vec![0u16; len as usize / 2 + 1];
            let mut len = (buf.len() * 2) as u32;
            WinHttpQueryHeaders(self.request.0, WINHTTP_QUERY_CUSTOM, PCWSTR(name.as_ptr()), Some(buf.as_mut_ptr().cast()), &mut len, null_mut()).ok()?;
            Some(String::from_utf16_lossy(&buf[..(len as usize / 2).min(buf.len())]))
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let want = buf.len().min(u32::MAX as usize) as u32;
        let mut got: u32 = 0;
        // SAFETY: WinHTTP writes at most `want` bytes into `buf`.
        unsafe { windows::Win32::Networking::WinHttp::WinHttpReadData(self.request.0, buf.as_mut_ptr().cast(), want, &mut got) }
            .map_err(http_error)?;
        Ok(got as usize)
    }
}

// -------------------------------------------------------------------------
// Authenticode
// -------------------------------------------------------------------------

/// WinVerifyTrust, as Windows checks a program before it runs it.
pub(super) struct Authenticode;

impl Trust for Authenticode {
    fn own_publisher(&self) -> Option<Publisher> {
        let exe = std::env::current_exe().ok()?;
        let file = File::open(&exe).ok()?;
        match check(&exe, &file, false) {
            Verdict::Signed { publisher, .. } => Some(publisher),
            other => {
                log::info!("update: this app's own signature: {other:?}");
                None
            }
        }
    }

    fn verify(&self, path: &Path, file: &File) -> Verdict {
        check(path, file, true)
    }
}

/// Windows' verdict on the file at `path`, read through `file`. `online`:
/// Windows checks revocation below the root when its servers answer. Its
/// policy decides the verdict if they don't. Reading the app's own publisher
/// uses only the local cache, without a revocation check.
fn check(path: &Path, file: &File, online: bool) -> Verdict {
    use windows_sys::Win32::Foundation::{HWND, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::WinTrust::*;
    let path_w = wide(path.as_os_str());
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: path_w.as_ptr(),
        hFile: file.as_raw_handle() as HANDLE,
        pgKnownSubject: null_mut(),
    };
    // SAFETY: all-zero is a valid WINTRUST_DATA (null pointers, no flags);
    // the fields the call reads are set below.
    let mut data: WINTRUST_DATA = unsafe { std::mem::zeroed() };
    data.cbStruct = size_of::<WINTRUST_DATA>() as u32;
    data.dwUIChoice = WTD_UI_NONE;
    data.fdwRevocationChecks = if online { WTD_REVOKE_WHOLECHAIN } else { WTD_REVOKE_NONE };
    data.dwUnionChoice = WTD_CHOICE_FILE;
    data.Anonymous.pFile = &mut info;
    data.dwStateAction = WTD_STATEACTION_VERIFY;
    data.dwProvFlags = WTD_DISABLE_MD2_MD4 | if online { WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT } else { WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // No window: Windows shows nothing and asks nobody.
    let no_window = INVALID_HANDLE_VALUE as HWND;
    // SAFETY: `data`, `info` and `path_w` live through both calls; the
    // state the first call opens is read before the second call closes it.
    unsafe {
        let status = WinVerifyTrust(no_window, &mut action, (&mut data as *mut WINTRUST_DATA).cast());
        let verdict = if status == 0 {
            match signer(data.hWVTStateData) {
                Some(publisher) => Verdict::Signed { publisher, version: file_version(path) },
                None => Verdict::NotSigned("no signing certificate".into()),
            }
        } else {
            refused(status)
        };
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(no_window, &mut action, (&mut data as *mut WINTRUST_DATA).cast());
        verdict
    }
}

/// The publisher of the primary signature that WinVerifyTrust accepted:
/// the subject of its signing (leaf) certificate.
///
/// # Safety
/// `state` is the state of a verification that succeeded and isn't closed.
unsafe fn signer(state: HANDLE) -> Option<Publisher> {
    use windows_sys::Win32::Security::Cryptography::{CertGetNameStringW, CERT_NAME_SIMPLE_DISPLAY_TYPE};
    use windows_sys::Win32::Security::WinTrust::{WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData};
    let data = WTHelperProvDataFromStateData(state);
    if data.is_null() {
        return None;
    }
    let signer = WTHelperGetProvSignerFromChain(data, 0, 0, 0);
    if signer.is_null() {
        return None;
    }
    let leaf = WTHelperGetProvCertFromChain(signer, 0);
    if leaf.is_null() || (*leaf).pCert.is_null() {
        return None;
    }
    let cert = (*leaf).pCert;
    let info = (*cert).pCertInfo;
    if info.is_null() {
        return None;
    }
    let subject = (*info).Subject;
    if subject.pbData.is_null() || subject.cbData == 0 {
        return None;
    }
    let encoded = std::slice::from_raw_parts(subject.pbData, subject.cbData as usize).to_vec();
    let mut name = [0u16; 256];
    let n = CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, null(), name.as_mut_ptr(), name.len() as u32) as usize;
    // `n` counts the terminating NUL.
    let name = String::from_utf16_lossy(&name[..n.saturating_sub(1).min(name.len())]);
    Some(Publisher { subject: encoded, name })
}

/// If Windows reports an unfinished check, keep its reason. Its own policy
/// decides whether a signature is accepted with revocation servers offline.
fn refused(status: i32) -> Verdict {
    const CRYPT_E_FILE_ERROR: u32 = 0x8009_2003;
    const CRYPT_E_NO_REVOCATION_CHECK: u32 = 0x8009_2012;
    const CRYPT_E_REVOCATION_OFFLINE: u32 = 0x8009_2013;
    const CERT_E_REVOCATION_FAILURE: u32 = 0x800B_010E;
    let words = windows::core::Error::from_hresult(windows::core::HRESULT(status)).message();
    let why = format!("{}, 0x{:08X}", message_words(&words), status as u32);
    match status as u32 {
        CRYPT_E_FILE_ERROR | CRYPT_E_NO_REVOCATION_CHECK | CRYPT_E_REVOCATION_OFFLINE | CERT_E_REVOCATION_FAILURE => Verdict::CouldntCheck(why),
        _ => Verdict::NotSigned(why),
    }
}

/// The file version in `path`'s own version resource (not a language
/// satellite's): `a.b.c.d`.
fn file_version(path: &Path) -> Option<[u16; 4]> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoExW, GetFileVersionInfoSizeExW, VerQueryValueW, FILE_VER_GET_NEUTRAL, VS_FIXEDFILEINFO,
    };
    let path_w = wide(path.as_os_str());
    let root = wide_str("\\");
    // SAFETY: the block is as long as Windows said it must be; VerQueryValueW
    // points into it, and the fixed part is read (unaligned) only when it is
    // as long as the structure.
    unsafe {
        let mut ignored = 0u32;
        let size = GetFileVersionInfoSizeExW(FILE_VER_GET_NEUTRAL, path_w.as_ptr(), &mut ignored);
        if size == 0 {
            return None;
        }
        let mut block = vec![0u8; size as usize];
        if GetFileVersionInfoExW(FILE_VER_GET_NEUTRAL, path_w.as_ptr(), 0, size, block.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let mut fixed: *mut c_void = null_mut();
        let mut len = 0u32;
        if VerQueryValueW(block.as_ptr().cast(), root.as_ptr(), &mut fixed, &mut len) == 0
            || fixed.is_null()
            || (len as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let f = std::ptr::read_unaligned(fixed as *const VS_FIXEDFILEINFO);
        if f.dwSignature != 0xFEEF_04BD {
            return None;
        }
        Some([(f.dwFileVersionMS >> 16) as u16, (f.dwFileVersionMS & 0xFFFF) as u16, (f.dwFileVersionLS >> 16) as u16, (f.dwFileVersionLS & 0xFFFF) as u16])
    }
}

// -------------------------------------------------------------------------
// The folder, the drive, the install, Setup
// -------------------------------------------------------------------------

pub(super) struct ThisPc;

impl System for ThisPc {
    fn folder(&self) -> Option<PathBuf> {
        crate::folders::local_dir().map(|d| d.join(super::FOLDER))
    }

    fn make_private(&self, dir: &Path) -> Result<(), String> {
        private_folder(dir)
    }

    fn free_bytes(&self, dir: &Path) -> Option<u64> {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let w = wide(dir.as_os_str());
        let mut free = 0u64;
        // SAFETY: the path is NUL-terminated; the outputs not wanted are null.
        (unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut free, null_mut(), null_mut()) } != 0).then_some(free)
    }

    fn install_dir(&self) -> Option<PathBuf> {
        match crate::platform::win::running_install_dir() {
            Ok(dir) => Some(dir),
            Err(e) => {
                log::info!("update: not updating in place: {e:#}");
                None
            }
        }
    }

    fn start_setup(&self, setup: &Path, switches: &[OsString]) -> Result<Box<dyn RunningSetup>, String> {
        start(setup, switches)
    }
}

/// A buffer Windows allocated with LocalAlloc, freed on drop.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: memory Windows handed over to be freed with LocalFree.
            unsafe { LocalFree(self.0) };
        }
    }
}

/// `sid` as text: `S-1-5-21-…`.
///
/// # Safety
/// `sid` is a valid SID.
unsafe fn sid_text(sid: *mut c_void) -> Result<String, String> {
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    let mut text: *mut u16 = null_mut();
    if ConvertSidToStringSidW(sid, &mut text) == 0 {
        return Err(last_os_error());
    }
    let owned = Local(text.cast());
    let len = (0..).take_while(|&i| *text.add(i) != 0).count();
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
    drop(owned);
    Ok(s)
}

/// This account's SID, as text.
fn account_sid() -> Result<String, String> {
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: the token handle is closed below; the buffer is u64-aligned and
    // as long as Windows said, and holds the TOKEN_USER it wrote.
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(last_os_error());
        }
        let mut len = 0u32;
        GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len);
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len);
        let err = last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(err);
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        sid_text(user.User.Sid)
    }
}

/// Make `dir` (its parents as usual) with permissions of its own: full
/// control for this account, SYSTEM and administrators, nothing for anyone
/// else, nothing inherited from above. A `dir` already there must be a
/// plain folder (not a link to another place) owned by this account, SYSTEM
/// or administrators; its permissions are set again.
fn private_folder(dir: &Path) -> Result<(), String> {
    use windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid, ACL, DACL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
    };
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

    let account = account_sid()?;
    // P: protected (nothing inherited); OICI: what is made inside gets the same.
    let sddl = wide_str(&format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{account})"));
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let dir_w = wide(dir.as_os_str());
    // SAFETY: the descriptor Windows builds from the string is freed by
    // `Local`; the attributes and the path outlive the calls that read them;
    // the owner read back points into a descriptor freed after it is used.
    unsafe {
        let mut sd: *mut c_void = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) == 0 {
            return Err(last_os_error());
        }
        let sd = Local(sd);
        let attributes = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: 0 };
        if CreateDirectoryW(dir_w.as_ptr(), &attributes) != 0 {
            return Ok(());
        }
        let err = GetLastError();
        if err != ERROR_ALREADY_EXISTS {
            return Err(io::Error::from_raw_os_error(err as i32).to_string());
        }
        let meta = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(format!("{} isn’t a plain folder", dir.display()));
        }
        let (mut owner, mut found) = (null_mut(), null_mut());
        let code = GetNamedSecurityInfoW(dir_w.as_ptr(), SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, null_mut(), null_mut(), null_mut(), &mut found);
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code as i32).to_string());
        }
        let found = Local(found);
        let ours = sid_text(owner).is_ok_and(|s| s == account)
            || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0
            || IsWellKnownSid(owner, WinLocalSystemSid) != 0;
        drop(found);
        if !ours {
            return Err(format!("{} belongs to another account", dir.display()));
        }
        let (mut present, mut defaulted, mut dacl) = (0, 0, null_mut::<ACL>());
        if GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) == 0 || present == 0 {
            return Err(last_os_error());
        }
        let code = SetNamedSecurityInfoW(
            dir_w.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null(),
        );
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code as i32).to_string());
        }
        Ok(())
    }
}

/// Arm deletion while the exclusive writer is open. Process exit closes
/// this handle even if the worker is still blocked in WinHTTP.
pub(super) fn delete_on_close(file: &File, delete: bool) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO};
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: u8::from(delete) };
    // SAFETY: the writer owns this handle with DELETE access and the structure lives through the call.
    let ok = unsafe { SetFileInformationByHandle(file.as_raw_handle() as HANDLE, FileDispositionInfo,
        (&disposition as *const FILE_DISPOSITION_INFO).cast(), size_of::<FILE_DISPOSITION_INFO>() as u32) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Windows' own folder, where Setup is started (only administrators can
/// change it).
fn system_dir() -> Option<Vec<u16>> {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = vec![0u16; 1024];
    // SAFETY: the buffer's length in UTF-16 units is passed with it.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    buf.truncate(n);
    buf.push(0);
    Some(buf)
}

/// Start Setup as this person, not elevated (see the module's docs,
/// *Starting Setup*); it shares no handle of the app's. Setup is started
/// outside a job the app may run in, where the job allows that: Setup
/// closes the app, and a job that ends its processes when it closes must
/// not take Setup with it.
fn start(setup: &Path, switches: &[OsString]) -> Result<Box<dyn RunningSetup>, String> {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows_sys::Win32::System::Threading::{CreateProcessW, CREATE_BREAKAWAY_FROM_JOB, PROCESS_INFORMATION, STARTUPINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
    let program = wide(setup.as_os_str());
    // "<Setup>" /APPUPDATE /DIR="<folder>": the program's own path first, as Windows
    // passes it to a program.
    let mut line: Vec<u16> = Vec::new();
    line.push(u16::from(b'"'));
    line.extend(setup.as_os_str().encode_wide());
    line.push(u16::from(b'"'));
    for s in switches {
        line.push(u16::from(b' '));
        line.extend(s.encode_wide());
    }
    line.push(0);
    let dir = system_dir();
    // SAFETY: all-zero is a valid STARTUPINFOW and PROCESS_INFORMATION; the
    // strings outlive the call; the thread handle Windows returns is closed
    // at once and the process handle by `Process`.
    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        // Let the Setup window come to the front after approval.
        AllowSetForegroundWindow(ASFW_ANY);
        let mut made = 0;
        // Outside the app's job first; a job that doesn't allow that refuses
        // with access denied, and Setup then starts in it.
        for flags in [CREATE_BREAKAWAY_FROM_JOB, 0] {
            // CreateProcessW may write to the command line: a fresh copy each time.
            let mut attempt = line.clone();
            made = CreateProcessW(
                program.as_ptr(),
                attempt.as_mut_ptr(),
                null(),
                null(),
                0,
                flags,
                null(),
                dir.as_ref().map_or(null(), |d| d.as_ptr()),
                &si,
                &mut pi,
            );
            if made != 0 || GetLastError() != ERROR_ACCESS_DENIED {
                break;
            }
        }
        if made == 0 {
            return Err(last_os_error());
        }
        CloseHandle(pi.hThread);
        Ok(Box::new(Process(pi.hProcess)))
    }
}

/// Setup's process, waited on for its end.
struct Process(HANDLE);

// SAFETY: a process handle may be waited on and closed from any thread.
unsafe impl Send for Process {}

impl RunningSetup for Process {
    fn wait(&mut self) -> Result<u32, String> {
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
        // SAFETY: a process handle this value owns.
        unsafe {
            if WaitForSingleObject(self.0, INFINITE) == windows_sys::Win32::Foundation::WAIT_FAILED {
                return Err(last_os_error());
            }
            let mut code = 0u32;
            if GetExitCodeProcess(self.0, &mut code) == 0 {
                return Err(last_os_error());
            }
            Ok(code)
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: closed once.
        unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_install::{self as update, Meter, Parts, RunDir, Stop};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn temp() -> RunDir {
        RunDir(Some(std::env::temp_dir().join(format!("sts-update-{:016x}", rand::random::<u64>()))))
    }

    #[test]
    fn only_the_release_api_receives_the_token() {
        let token = "test-token";
        let http = WinHttp { token: Some(token.into()) };
        let headers = |http: &WinHttp, host: &str| String::from_utf16(&http.headers(host, "application/json")).unwrap();
        assert!(headers(&http, crate::update_check::API_HOST).contains("Authorization: Bearer test-token\r\n"));
        for host in update::DOWNLOAD_HOSTS {
            assert!(!headers(&http, host).contains(token));
        }
        assert!(!headers(&WinHttp::default(), crate::update_check::API_HOST).contains("Authorization"));
    }

    #[test]
    fn private_folder_is_protected_on_creation_and_reuse() {
        use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows_sys::Win32::Security::{GetSecurityDescriptorControl, DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED};
        let dir = temp();
        for _ in 0..2 {
            private_folder(dir.path()).unwrap();
            let path = wide(dir.path().as_os_str());
            let mut sd = null_mut();
            let (mut control, mut revision) = (0, 0);
            // SAFETY: Local frees the allocated descriptor after reading its control.
            unsafe {
                assert_eq!(
                    GetNamedSecurityInfoW(
                        path.as_ptr(),
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION,
                        null_mut(),
                        null_mut(),
                        null_mut(),
                        null_mut(),
                        &mut sd
                    ),
                    0
                );
                let sd = Local(sd);
                assert_ne!(GetSecurityDescriptorControl(sd.0, &mut control, &mut revision), 0);
            }
            assert_ne!(control & SE_DACL_PROTECTED, 0);
        }
    }

    #[test]
    fn windows_reads_the_version_and_refuses_an_unsigned_file() {
        let dir = temp();
        private_folder(dir.path()).unwrap();
        let path = dir.path().join("unsigned.exe");
        std::fs::write(&path, b"unsigned file").unwrap();
        assert!(matches!(check(&path, &update::hold(&path, update::Limits::default()).unwrap(), true), Verdict::NotSigned(_)));
        assert!(file_version(&PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/kernel32.dll")).is_some());
        assert!(matches!(refused(0x80092003u32 as i32), Verdict::CouldntCheck(_)));
        assert_eq!(message_words("  first \r\n second.  "), "first second");
        assert_eq!(message_words(&"é".repeat(240)).chars().count(), 200);
    }

    #[test]
    fn holding_setup_waits_for_an_exclusive_writer() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp();
        private_folder(dir.path()).unwrap();
        let path = dir.path().join("setup.exe");
        let writer = std::fs::OpenOptions::new().create_new(true).write(true).share_mode(0).open(&path).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(writer);
        });
        let _held = update::hold(&path, update::Limits::default()).unwrap();
        release.join().unwrap();
    }

    struct Recording {
        http: WinHttp,
        last: Mutex<Option<String>>,
    }

    impl Transport for Recording {
        fn get(&self, url: &url::Url, accept: &str) -> Result<Box<dyn Reply>, String> {
            *self.last.lock().unwrap() = url.host_str().map(str::to_owned);
            self.http.get(url, accept)
        }
    }

    #[test]
    #[ignore = "uses GitHub and Windows signature verification"]
    fn live_update_download() {
        let net = Arc::new(Recording { http: WinHttp { token: std::env::var("GITHUB_TOKEN").ok() }, last: Mutex::default() });
        let release = match update::latest(&*net) {
            Err(Stop::RateLimited) => {
                use std::io::Write;
                let _ = writeln!(std::io::stderr(), "GitHub's rate limit was reached. Skipping the live download.");
                return;
            }
            result => result.unwrap(),
        };
        let asset = release.installer.as_ref().expect("release has Setup");
        let parts = Parts { net: net.clone(), trust: Arc::new(Authenticode), system: Arc::new(ThisPc) };
        let reply = update::fetch(&*net, &asset.url, update::DOWNLOAD_HOSTS, "application/octet-stream").unwrap();
        let last = net.last.lock().unwrap().clone().unwrap();
        assert!(update::DOWNLOAD_HOSTS.contains(&last.as_str()) && last != "github.com", "{last}");
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.header("content-length").and_then(|h| h.parse::<u64>().ok()), Some(asset.size));
        drop(reply);
        let dir = temp();
        ThisPc.make_private(dir.path()).unwrap();
        let download = update::download(&parts, asset, &release.version.to_string(), dir.path(), &Meter::default(), &|| false).unwrap();
        let path = download.file.0.as_deref().unwrap();
        let held = update::hold(path, update::Limits::default()).unwrap();
        let verdict = Authenticode.verify(path, &held);
        let Verdict::Signed { version, .. } = verdict else { panic!("{verdict:?}") };
        assert!(update::version_fits(version, &release.version, &semver::Version::new(0, 0, 0)));
    }
}
