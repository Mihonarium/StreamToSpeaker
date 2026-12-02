//! Resource lifetimes match the media thread. Windows may decline any hint.
use std::net::SocketAddr;
use std::os::windows::io::AsRawSocket;
use std::ptr::{null, null_mut};
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::NetworkManagement::QoS::*;
use windows_sys::Win32::System::Threading::*;

pub struct Period(u32);
impl Period {
    pub fn request() -> Option<Self> {
        let ms = super::pacing::MEDIA_TIMER_PERIOD_MS?;
        // SAFETY: winmm accepts a resolution in whole milliseconds.
        (unsafe { timeBeginPeriod(ms) } == 0).then(|| Self(ms))
    }
}
impl Drop for Period {
    fn drop(&mut self) {
        unsafe {
            timeEndPeriod(self.0);
        }
    }
}

struct Timer(HANDLE);
impl Timer {
    fn new() -> Self {
        let handle = if super::pacing::HIGH_RES_MEDIA_TIMER {
            unsafe {
                CreateWaitableTimerExW(
                    null(),
                    null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
                )
            }
        } else {
            null_mut()
        };
        Self(handle)
    }
    fn wait(&self, d: Duration) -> bool {
        let ticks = -(d.as_nanos().div_ceil(100).clamp(1, i64::MAX as u128) as i64);
        // SAFETY: this thread owns the timer; negative due times are relative.
        unsafe {
            !self.0.is_null()
                && SetWaitableTimer(self.0, &ticks, 0, None, null(), 0) != 0
                && WaitForSingleObject(self.0, INFINITE) == WAIT_OBJECT_0
        }
    }
}
impl Drop for Timer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}
pub fn sleep(d: Duration) {
    thread_local! { static TIMER: Timer = Timer::new(); }
    if !TIMER.with(|timer| timer.wait(d)) {
        std::thread::sleep(d);
    }
}

/// qWAVE classifies the socket, then sets its explicit DSCP. Closing the
/// handle releases its flow. Driver and network policy can override marking.
pub struct MediaFlow(HANDLE);
impl MediaFlow {
    pub fn request(socket: &impl AsRawSocket, destination: SocketAddr) -> Option<Self> {
        if !super::pacing::MARK_MEDIA_EF {
            return None;
        }
        let version = QOS_VERSION {
            MajorVersion: 1,
            MinorVersion: 0,
        };
        let mut handle = null_mut();
        if unsafe { QOSCreateHandle(&version, &mut handle) } == 0 {
            return None;
        }
        let flow = Self(handle);
        let addr = socket2::SockAddr::from(destination);
        let mut id = 0;
        // SAFETY: the sender keeps the socket open and addr is live for this call.
        let ok = unsafe {
            QOSAddSocketToFlow(
                handle,
                socket.as_raw_socket() as usize,
                addr.as_ptr().cast(),
                QOSTrafficTypeVoice,
                QOS_NON_ADAPTIVE_FLOW,
                &mut id,
            )
        };
        if ok == 0 {
            return None;
        }
        // Voice selects the traffic class. Its default codepoint can differ
        // from EF. Release the flow if policy refuses the explicit mark.
        let marked = request_dscp(id, |flow_id, codepoint| unsafe {
            QOSSetFlow(
                handle,
                flow_id,
                QOSSetOutgoingDSCPValue,
                size_of::<u32>() as u32,
                std::ptr::from_ref(&codepoint).cast(),
                0,
                null_mut(),
            ) != 0
        });
        marked.then_some(flow)
    }
}
fn request_dscp(flow: u32, set: impl FnOnce(u32, u32) -> bool) -> bool {
    set(flow, super::pacing::MEDIA_DSCP_EF)
}

impl Drop for MediaFlow {
    fn drop(&mut self) {
        unsafe {
            QOSCloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn media_flow_asks_for_exactly_ef_and_respects_a_refusal() {
        for accepted in [true, false] {
            assert_eq!(
                request_dscp(77, |id, value| {
                    assert_eq!((id, value.to_ne_bytes()), (77, 46u32.to_ne_bytes()));
                    accepted
                }),
                accepted
            );
        }
    }

    #[test]
    fn media_thread_can_request_and_release_its_one_ms_period_and_fine_timer() {
        let _period = Period::request().expect("Windows accepted a 1 ms multimedia period");
        let timer = Timer::new();
        assert!(timer.wait(Duration::from_micros(100)));
    }
}
