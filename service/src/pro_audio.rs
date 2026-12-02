//! The "Pro Audio" scheduling class (MMCSS) for a thread whose timing the
//! sound depends on: Windows runs such a thread ahead of ordinary work, so
//! a busy PC delays it less. The class is asked for on the thread itself
//! and given back when the guard is dropped there. Elsewhere it is a guard
//! that does nothing.

/// Holds the calling thread in the "Pro Audio" class until dropped. Made
/// and dropped on the same thread.
pub(crate) struct ProAudio {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl ProAudio {
    /// Ask Windows to schedule the calling thread as "Pro Audio". `who`
    /// names the thread in the log when Windows refuses; the thread then
    /// runs at its ordinary priority.
    pub(crate) fn for_this_thread(who: &str) -> Self {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
            let task: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
            let mut task_index: u32 = 0;
            // SAFETY: a NUL-terminated wide string and a valid u32 pointer.
            let handle = unsafe { AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut task_index) };
            if handle.is_null() {
                log::warn!("{}: couldn't give the thread the Pro Audio priority", who);
            }
            Self { handle }
        }
        #[cfg(not(windows))]
        {
            let _ = who;
            Self {}
        }
    }
}

impl Drop for ProAudio {
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.handle.is_null() {
            // SAFETY: obtained from AvSetMmThreadCharacteristicsW on this thread.
            unsafe { windows_sys::Win32::System::Threading::AvRevertMmThreadCharacteristics(self.handle) };
        }
    }
}
