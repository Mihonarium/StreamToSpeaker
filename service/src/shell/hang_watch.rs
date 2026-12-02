//! Notices when the window thread stops drawing, and writes where it is.
//!
//! One thread draws every window and answers every click. When it waits
//! on something that never answers, the tray icon stays and the sound goes
//! on, but nothing in the app reacts. A second thread checks every two
//! seconds that a frame was drawn and asks for one when none was. After
//! ten seconds without a frame it writes the window thread's call stack to
//! the log, and it says so when frames come again.

/// Seconds between two checks.
const EVERY: u64 = 2;
/// Checks without a frame before the stack is written (ten seconds).
const MISSES: u32 = 5;
/// Further checks before a stall that lasts is written again (a minute).
const AGAIN: u32 = 30;
/// How often one stall is written.
const WRITES: u32 = 3;

/// What a check found that belongs in the log.
#[derive(Debug, PartialEq, Eq)]
pub enum Note {
    /// No frame for this long: write the stack.
    Stalled { seconds: u64 },
    /// Frames come again, after a stall that was written.
    Drawing { seconds: u64 },
}

/// The checks since the last frame.
#[derive(Debug, Default)]
pub struct Misses {
    missed: u32,
    written: u32,
}

impl Misses {
    /// One check: `drew` when a frame was drawn since the check before.
    pub fn check(&mut self, drew: bool) -> Option<Note> {
        if drew {
            let was = std::mem::take(self);
            return (was.written > 0).then(|| Note::Drawing { seconds: u64::from(was.missed) * EVERY });
        }
        self.missed += 1;
        let due = self.missed == MISSES || (self.missed > MISSES && (self.missed - MISSES) % AGAIN == 0);
        if due && self.written < WRITES {
            self.written += 1;
            return Some(Note::Stalled { seconds: u64::from(self.missed) * EVERY });
        }
        None
    }
}

#[cfg(windows)]
pub use watch::HangWatch;

#[cfg(windows)]
mod watch {
    use super::{Misses, Note, EVERY};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// The watch on the thread that started it.
    pub struct HangWatch {
        frames: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
    }

    impl HangWatch {
        /// Watch the calling thread. `ask` asks it for a frame. `more`
        /// adds what the caller knows to the note of a stall; it is asked
        /// after the stack is written, because it may wait on a lock the
        /// stalled thread holds.
        pub fn start(ask: impl Fn() + Send + 'static, more: impl Fn() -> String + Send + 'static) -> HangWatch {
            let (frames, stop) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
            let thread = super::stack::current_thread();
            let (drawn, stopped) = (frames.clone(), stop.clone());
            let spawned = std::thread::Builder::new().name("stream-to-speaker-hang-watch".into()).spawn(move || {
                let mut misses = Misses::default();
                let mut seen = drawn.load(Ordering::Relaxed);
                loop {
                    std::thread::sleep(Duration::from_secs(EVERY));
                    if stopped.load(Ordering::Relaxed) {
                        return;
                    }
                    let now = drawn.load(Ordering::Relaxed);
                    match misses.check(now != seen) {
                        Some(Note::Stalled { seconds }) => {
                            log::warn!("shell: the window thread hasn't drawn a frame for {seconds} s. It is in: {}", super::stack::of(thread));
                            log::warn!("shell: the window thread's windows: {}", super::stack::windows(thread));
                            log::warn!("shell: when it stopped: {}", more());
                        }
                        Some(Note::Drawing { seconds }) => log::info!("shell: the window thread draws again, after {seconds} s"),
                        None => {}
                    }
                    if now == seen {
                        ask();
                    }
                    seen = now;
                }
            });
            if let Err(e) = spawned {
                log::warn!("shell: nothing watches the window thread: {e}");
            }
            HangWatch { frames, stop }
        }

        /// The window thread drew a frame.
        pub fn frame(&self) {
            self.frames.fetch_add(1, Ordering::Relaxed);
        }

        /// The app is closing: frames end on purpose.
        pub fn stop(&self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    impl Drop for HangWatch {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

/// Another thread's call stack, as text.
#[cfg(all(windows, target_arch = "x86_64"))]
mod stack {
    use std::sync::mpsc::{channel, RecvTimeoutError};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE, HMODULE};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        GetThreadContext, ReadProcessMemory, RtlLookupFunctionEntry, RtlVirtualUnwind, CONTEXT, CONTEXT_FULL_AMD64, UNW_FLAG_NHANDLER,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION,
        THREAD_SUSPEND_RESUME,
    };

    const FRAMES: usize = 40;

    pub fn current_thread() -> u32 {
        // SAFETY: no arguments.
        unsafe { GetCurrentThreadId() }
    }

    #[repr(C, align(16))]
    struct Registers(CONTEXT);

    /// The addresses `thread` returns to, innermost first. The thread is
    /// stopped while they are read, and nothing is allocated meanwhile: it
    /// may hold the heap's lock.
    ///
    /// SAFETY: `thread` is a thread of this process, opened to be stopped
    /// and read.
    unsafe fn addresses(thread: HANDLE, out: &mut [u64; FRAMES]) -> usize {
        if SuspendThread(thread) == u32::MAX {
            return 0;
        }
        let mut regs: Registers = std::mem::zeroed();
        regs.0.ContextFlags = CONTEXT_FULL_AMD64;
        let mut n = 0;
        if GetThreadContext(thread, &mut regs.0) != 0 {
            while n < FRAMES && regs.0.Rip != 0 {
                out[n] = regs.0.Rip;
                n += 1;
                let mut base = 0u64;
                let entry = RtlLookupFunctionEntry(regs.0.Rip, &mut base, std::ptr::null_mut());
                if entry.is_null() {
                    // A function without unwind data: the address it
                    // returns to is on top of its stack.
                    let (mut to, mut read) = (0u64, 0usize);
                    if ReadProcessMemory(GetCurrentProcess(), regs.0.Rsp as *const _, (&mut to as *mut u64).cast(), 8, &mut read) == 0 || read != 8 {
                        break;
                    }
                    regs.0.Rip = to;
                    regs.0.Rsp += 8;
                } else {
                    let (mut data, mut frame) = (std::ptr::null_mut(), 0u64);
                    RtlVirtualUnwind(UNW_FLAG_NHANDLER, base, regs.0.Rip, entry, &mut regs.0, &mut data, &mut frame, std::ptr::null_mut());
                }
            }
        }
        ResumeThread(thread);
        n
    }

    /// The export of the module at `base` that starts last before `rva`,
    /// and where it starts.
    ///
    /// SAFETY: `base` is a loaded module that stays loaded.
    unsafe fn export_before(base: *const u8, rva: u32) -> Option<(String, u32)> {
        let u32_at = |at: usize| (base.add(at) as *const u32).read_unaligned();
        let u16_at = |at: usize| (base.add(at) as *const u16).read_unaligned();
        if u16_at(0) != 0x5A4D {
            return None;
        }
        let pe = u32_at(0x3C) as usize;
        // A 64-bit image: its optional header starts 24 bytes in, and the
        // export directory is the first entry of its table, 112 bytes on.
        if u32_at(pe) != 0x4550 || u16_at(pe + 24) != 0x20B {
            return None;
        }
        let (dir, size) = (u32_at(pe + 136) as usize, u32_at(pe + 140) as usize);
        if dir == 0 || size == 0 {
            return None;
        }
        let (count, names) = (u32_at(dir + 20), u32_at(dir + 24).min(20_000) as usize);
        let (functions, name_at, ordinals) = (u32_at(dir + 28) as usize, u32_at(dir + 32) as usize, u32_at(dir + 36) as usize);
        let mut best: Option<(u32, usize)> = None;
        for i in 0..names {
            let ordinal = u32::from(u16_at(ordinals + 2 * i));
            if ordinal >= count {
                continue;
            }
            let start = u32_at(functions + 4 * ordinal as usize);
            // An export inside the directory names another module's.
            let forwarded = (dir..dir + size).contains(&(start as usize));
            if start <= rva && !forwarded && best.is_none_or(|(b, _)| start > b) {
                best = Some((start, u32_at(name_at + 4 * i) as usize));
            }
        }
        let (start, name) = best?;
        Some((std::ffi::CStr::from_ptr(base.add(name).cast()).to_string_lossy().into_owned(), start))
    }

    /// `module!export+offset`. The nearest export stands for the function,
    /// which tells which call of Windows a thread waits in. This program
    /// exports nothing: its addresses stay `program+offset`, to look up in
    /// the build's symbols.
    ///
    /// SAFETY: none beyond the calls': the module is held while it is read.
    unsafe fn name(address: u64) -> String {
        let mut module: HMODULE = std::ptr::null_mut();
        if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, address as *const u16, &mut module) == 0 || module.is_null() {
            return format!("{address:#x}");
        }
        let mut path = [0u16; 260];
        let len = (GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) as usize).min(path.len());
        let path = String::from_utf16_lossy(&path[..len]);
        let file = path.rsplit(['\\', '/']).next().unwrap_or("?");
        let rva = (address - module as u64) as u32;
        let text = match export_before(module as *const u8, rva) {
            Some((export, start)) => format!("{file}!{export}+{:#x}", rva - start),
            None => format!("{file}+{rva:#x}"),
        };
        FreeLibrary(module);
        text
    }

    /// What Windows says the thread's windows are doing: whether a menu is
    /// open on it, and which of its windows is active, has the keyboard
    /// and has the mouse.
    pub fn windows(thread: u32) -> String {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetClassNameW, GetGUIThreadInfo, GUITHREADINFO, GUI_INMENUMODE, GUI_INMOVESIZE, GUI_POPUPMENUMODE, GUI_SYSTEMMENUMODE,
        };
        // SAFETY: the structure is zeroed and carries its size; the class
        // names are read into a buffer of the length given.
        unsafe {
            let mut info: GUITHREADINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(thread, &mut info) == 0 {
                return "(Windows didn't say)".to_string();
            }
            let class = |hwnd: windows_sys::Win32::Foundation::HWND| {
                if hwnd.is_null() {
                    return "none".to_string();
                }
                let mut name = [0u16; 128];
                let len = GetClassNameW(hwnd, name.as_mut_ptr(), name.len() as i32).max(0) as usize;
                String::from_utf16_lossy(&name[..len.min(name.len())])
            };
            let menu = match info.flags {
                f if f & GUI_SYSTEMMENUMODE != 0 => "a window's own menu is open",
                f if f & GUI_POPUPMENUMODE != 0 => "a pop-up menu is open",
                f if f & GUI_INMENUMODE != 0 => "a menu is open",
                _ => "no menu is open",
            };
            let moving = if info.flags & GUI_INMOVESIZE != 0 { ", a window is being moved or sized" } else { "" };
            format!(
                "{menu}{moving}; active: {}, keyboard: {}, mouse: {}, menu's owner: {}",
                class(info.hwndActive),
                class(info.hwndFocus),
                class(info.hwndCapture),
                class(info.hwndMenuOwner)
            )
        }
    }

    /// The call stack of `thread`, innermost call first.
    pub fn of(thread: u32) -> String {
        // SAFETY: the handle is this process's own thread, checked and
        // closed here; `addresses` and `name` get what they require.
        unsafe {
            let handle = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, thread);
            if handle.is_null() {
                return "(Windows didn't open the thread)".to_string();
            }
            // Should reading wait on a lock the stopped thread holds, let
            // the thread go on after two seconds.
            let (done, wait) = channel::<()>();
            let stopped = handle as usize;
            let rescue = std::thread::Builder::new().name("stream-to-speaker-hang-rescue".into()).spawn(move || {
                if wait.recv_timeout(Duration::from_secs(2)) == Err(RecvTimeoutError::Timeout) {
                    ResumeThread(stopped as HANDLE);
                }
            });
            let Ok(rescue) = rescue else {
                CloseHandle(handle);
                return "(no thread to read it with)".to_string();
            };
            let mut found = [0u64; FRAMES];
            let n = addresses(handle, &mut found);
            let _ = done.send(());
            let _ = rescue.join();
            CloseHandle(handle);
            if n == 0 {
                return "(Windows didn't give its stack)".to_string();
            }
            found[..n].iter().map(|a| name(*a)).collect::<Vec<_>>().join("; ")
        }
    }
}

#[cfg(all(windows, not(target_arch = "x86_64")))]
mod stack {
    pub fn current_thread() -> u32 {
        0
    }

    pub fn of(_thread: u32) -> String {
        "(the stack isn't read on this processor)".to_string()
    }

    pub fn windows(_thread: u32) -> String {
        "(not read on this processor)".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stall_is_written_after_ten_seconds_then_each_minute_three_times_and_its_end_once() {
        let mut misses = Misses::default();
        let notes: Vec<Note> = (0..200).filter_map(|_| misses.check(false)).collect();
        assert_eq!(notes, [Note::Stalled { seconds: 10 }, Note::Stalled { seconds: 70 }, Note::Stalled { seconds: 130 }]);
        assert_eq!(misses.check(true), Some(Note::Drawing { seconds: 400 }));
        assert_eq!(misses.check(true), None);
        // Four checks without a frame are not a stall, and their end is not news.
        for _ in 0..4 {
            assert_eq!(misses.check(false), None);
        }
        assert_eq!(misses.check(true), None);
        // The next stall is written from the start again.
        let notes: Vec<Note> = (0..5).filter_map(|_| misses.check(false)).collect();
        assert_eq!(notes, [Note::Stalled { seconds: 10 }]);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn the_stack_of_a_waiting_thread_names_the_wait_and_the_code_that_called_it() {
        let (id, got_id) = std::sync::mpsc::channel();
        let (go_on, wait) = std::sync::mpsc::channel::<()>();
        let waiting = std::thread::spawn(move || {
            id.send(stack::current_thread()).unwrap();
            let _ = wait.recv();
        });
        let thread = got_id.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let text = stack::of(thread);
        drop(go_on);
        waiting.join().unwrap();
        let frames: Vec<&str> = text.split("; ").collect();
        assert!(frames[0].starts_with("ntdll.dll!"), "the innermost call is the wait in Windows: {text}");
        assert!(frames.iter().any(|f| f.contains(".exe+0x")), "this program's own calls are there: {text}");
        assert!(frames.len() >= 4, "{text}");
    }
}
