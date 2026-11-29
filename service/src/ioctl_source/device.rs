//! Windowless Plug and Play notifications and interruptible driver IOCTLs.

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};

use anyhow::{ensure, Result};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};

use crate::driver_removal::{DeviceFiles, Notice, Phase};

struct DeviceHandle(OwnedHandle);

impl Drop for DeviceHandle {
    fn drop(&mut self) {
        // SAFETY: request cancellation of any pending read, on any thread.
        // Its caller keeps the OVERLAPPED and buffers until Windows signals
        // completion. OwnedHandle then closes the file before we return.
        unsafe { CancelIoEx(self.0.as_raw_handle(), null()) };
    }
}

type Files = Mutex<DeviceFiles<DeviceHandle>>;

struct Registration {
    notification: HCMNOTIFICATION,
    files: Arc<Files>,
}

// The registration can be released by any thread other than its callback.
unsafe impl Send for Registration {}
unsafe impl Sync for Registration {}

impl Registration {
    fn new(mut filter: CM_NOTIFY_FILTER, files: &Arc<Files>) -> Result<Self> {
        filter.cbSize = size_of::<CM_NOTIFY_FILTER>() as u32;
        let mut notification = null_mut();
        // SAFETY: files stays alive through registration and unregistration.
        let rc = unsafe {
            CM_Register_Notification(
                &filter,
                Arc::as_ptr(files).cast(),
                Some(notify),
                &mut notification,
            )
        };
        ensure!(
            rc == CR_SUCCESS,
            "Register sound device notification: CONFIGRET {rc}"
        );
        Ok(Self {
            notification,
            files: files.clone(),
        })
    }

    fn handle(handle: &OwnedHandle, files: &Arc<Files>) -> Result<Self> {
        // SAFETY: zero flags and reserved fields, with the DEVICEHANDLE union member.
        let mut filter: CM_NOTIFY_FILTER = unsafe { zeroed() };
        filter.FilterType = CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE;
        filter.u.DeviceHandle.hTarget = handle.as_raw_handle();
        Self::new(filter, files)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: only an opening or retiring client unregisters. This waits
        // for callbacks, and none of those callers holds the files mutex.
        let rc = unsafe { CM_Unregister_Notification(self.notification) };
        if rc != CR_SUCCESS {
            log::error!("Unregister sound device notification: CONFIGRET {rc}");
            // Windows may still deliver a notice to this context.
            std::mem::forget(self.files.clone());
        }
    }
}

unsafe extern "system" fn notify(
    _: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    let notice = match action {
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE | CM_NOTIFY_ACTION_DEVICEREMOVEPENDING => {
            Notice::QueryRemove
        }
        CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE | CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL => {
            Notice::Removed
        }
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED => Notice::QueryFailed,
        CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL => Notice::Arrived,
        _ => return 0,
    };
    // SAFETY: the registration owns the context until callbacks have returned.
    // The file mutex covers only issuing or collecting an IOCTL, never waiting
    // for a packet. Closing the overlapped handles cancels outstanding reads.
    let files = unsafe { &*context.cast::<Files>() };
    let (before, after) = {
        let mut files = files.lock().unwrap();
        let before = files.open_files();
        files.notice(notice);
        (before, files.open_files())
    };
    // Rare, and the first thing to look for when a driver install asks for
    // a restart: what Windows said, and what the app still held.
    let what = match notice {
        Notice::QueryRemove => "Windows asks the app to let go of the sound device",
        Notice::QueryFailed => "Windows keeps the sound device after all",
        Notice::Removed => "Windows removed the sound device",
        Notice::Arrived => "the sound device is there again",
    };
    log::info!("{what} (the app had {before} of its files open, now {after})");
    0
}

// Only clients take this lock. Keeping the watch after the readers let go
// lets it hear both a failed query-remove and the returning interface.
static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

struct Watch {
    files: Arc<Files>,
    _interface: Registration,
    topology: Vec<Registration>,
}

impl Watch {
    fn new() -> Result<Self> {
        let files = Arc::new(Mutex::new(DeviceFiles::new()));
        // SAFETY: zero flags and reserved fields, with the DEVICEINTERFACE union member.
        let mut filter: CM_NOTIFY_FILTER = unsafe { zeroed() };
        filter.FilterType = CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE;
        filter.u.DeviceInterface.ClassGuid = super::GUID_DEVINTERFACE_STREAM_TO_SPEAKER;
        let arrival = Registration::new(filter, &files)?;
        Ok(Self {
            files,
            _interface: arrival,
            topology: Vec::new(),
        })
    }

    fn watch_topology(&mut self) -> Result<()> {
        if self.topology.is_empty() {
            // A legacy control file isn't on the audio adapter's PnP stack.
            // Its paired topology filter gets the adapter's query-remove.
            let handles = crate::platform::win::topology_handles()?;
            let registrations = handles
                .iter()
                .map(|handle| Registration::handle(handle, &self.files))
                .collect::<Result<Vec<_>>>()?;
            let mut files = self.files.lock().unwrap();
            for handle in handles {
                files.insert(DeviceHandle(handle))?;
            }
            self.topology = registrations;
        }
        Ok(())
    }
}

pub(super) struct DeviceFile {
    files: Arc<Files>,
    id: usize,
    _notification: Option<Registration>,
    // One manual-reset event, used by one request at a time on this file.
    event: Mutex<OwnedHandle>,
}

impl DeviceFile {
    pub(super) fn open() -> Result<Self> {
        let mut current = WATCH.lock().unwrap();
        match current
            .as_ref()
            .map(|watch| watch.files.lock().unwrap().phase)
        {
            Some(Phase::QueryRemove) => anyhow::bail!("Windows is restarting the sound device"),
            Some(Phase::Open) => {}
            Some(Phase::Reopen) | None => *current = Some(Watch::new()?),
        }
        let watch = current.as_mut().unwrap();
        let (file, legacy) = match super::open_via_interface_guid() {
            Ok(file) => (file, false),
            Err(e) => {
                log::debug!("Opening the sound driver's control link: {e}");
                watch.watch_topology()?;
                (super::open_via_symbolic_link()?, true)
            }
        };
        let notification = match Registration::handle(&file, &watch.files) {
            Ok(registration) => Some(registration),
            Err(e) if legacy => {
                // Windows can reject a handle filter for a non-PnP control
                // file. The audio adapter's registered handle covers it.
                log::debug!(
                    "Using the sound device's topology notification for its control file: {e}"
                );
                None
            }
            Err(e) => return Err(e),
        };
        // SAFETY: private, unnamed, manual-reset event owned by this file.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let event = Mutex::new(unsafe { OwnedHandle::from_raw_handle(event) });
        let id = watch.files.lock().unwrap().insert(DeviceHandle(file))?;
        Ok(Self {
            files: watch.files.clone(),
            id,
            _notification: notification,
            event,
        })
    }

    /// The input and output buffers must remain valid for the whole call.
    pub(super) unsafe fn ioctl(
        &self,
        code: u32,
        input: *const c_void,
        input_len: u32,
        output: *mut c_void,
        output_len: u32,
    ) -> io::Result<u32> {
        let event = self.event.lock().unwrap();
        let mut request: OVERLAPPED = unsafe { zeroed() };
        request.hEvent = event.as_raw_handle();
        let mut bytes = 0;
        {
            let files = self.files.lock().unwrap();
            let file = files.get(self.id)?.0.as_raw_handle();
            // SAFETY: the previous request has finished and the event is ours.
            if unsafe { ResetEvent(request.hEvent) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if unsafe {
                DeviceIoControl(
                    file,
                    code,
                    input,
                    input_len,
                    output,
                    output_len,
                    &mut bytes,
                    &mut request,
                )
            } != 0
            {
                return Ok(bytes);
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }
        // Keep the buffers and OVERLAPPED alive until Windows has finished
        // with both, including when removal cancelled the request. Waiting
        // uses the event so a closed/recycled device handle is never used.
        if unsafe { WaitForSingleObject(request.hEvent, INFINITE) } != WAIT_OBJECT_0 {
            // Returning with outstanding kernel writes to the stack is unsafe.
            std::process::abort();
        }
        let files = self.files.lock().unwrap();
        let file = files.get(self.id)?.0.as_raw_handle();
        if unsafe { GetOverlappedResult(file, &request, &mut bytes, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(bytes)
    }
}

impl Drop for DeviceFile {
    fn drop(&mut self) {
        self.files.lock().unwrap().close(self.id);
    }
}
