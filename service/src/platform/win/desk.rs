//! Windows' screen reader setting and the built-in Narrator.

use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::BOOL;
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETSCREENREADER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

#[derive(Default)]
pub(super) struct WindowsDesk {
    reader: Mutex<Option<(Instant, bool)>>,
    popups: Mutex<Option<(Instant, crate::platform::PopupSettings)>>,
}

impl crate::platform::Desk for WindowsDesk {
    fn popup_settings(&self) -> crate::platform::PopupSettings {
        use windows_sys::Win32::UI::{Shell::{SHQueryUserNotificationState, QUNS_ACCEPTS_NOTIFICATIONS},
            WindowsAndMessaging::{SystemParametersInfoW, SPI_GETMESSAGEDURATION}};
        use windows::UI::Notifications::{ToastNotificationManager, ToastNotificationMode};
        let mut cache = self.popups.lock().unwrap();
        if let Some((at, settings)) = *cache {
            if at.elapsed() < Duration::from_secs(1) { return settings; }
        }
        // The engine can ask from a worker that hasn't used WinRT yet.
        let _apartment = super::Apartment::enter().ok();
        let restricted = ToastNotificationManager::GetDefault().and_then(|user| user.NotificationMode())
            .is_ok_and(|mode| matches!(mode, ToastNotificationMode::PriorityOnly | ToastNotificationMode::AlarmsOnly));
        let mut minimum_seconds = 0u32;
        let mut state = 0;
        // Both calls write a single 32-bit value.
        let settings = unsafe {
            SystemParametersInfoW(SPI_GETMESSAGEDURATION, 0, (&raw mut minimum_seconds).cast(), 0);
            let quiet_desktop = SHQueryUserNotificationState(&mut state) >= 0 && state != QUNS_ACCEPTS_NOTIFICATIONS;
            crate::platform::PopupSettings { minimum_seconds, quiet_desktop: restricted || quiet_desktop }
        };
        *cache = Some((Instant::now(), settings));
        settings
    }

    fn screen_reader(&self) -> bool {
        let mut cached = self.reader.lock().unwrap();
        if let Some((at, running)) = *cached {
            if at.elapsed() < Duration::from_secs(1) {
                return running;
            }
        }
        let mut enabled = BOOL::default();
        // SAFETY: SPI_GETSCREENREADER writes one BOOL to this local variable.
        let set = unsafe {
            SystemParametersInfoW(
                SPI_GETSCREENREADER,
                0,
                Some((&raw mut enabled).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        }
        .is_ok()
            && enabled.as_bool();
        let running = set || super::find_process(|_, file| file.eq_ignore_ascii_case("Narrator.exe"));
        *cached = Some((Instant::now(), running));
        running
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Desk;

    #[test]
    fn reads_the_desktop_setting() {
        let desk = WindowsDesk::default();
        let _ = desk.screen_reader();
    }
}
