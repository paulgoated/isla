//! Quick settings for the Kontrol tab: Wi-Fi and Bluetooth radios, dark
//! mode, keep-awake and lock.

use std::time::{Duration, Instant};
use windows::core::{w, Result};
use windows::Devices::Radios::{Radio, RadioAccessStatus, RadioKind, RadioState};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::Registry::{RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD, RRF_RT_REG_DWORD};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Toggle {
    Wifi,
    Bluetooth,
    Dark,
    Awake,
    Lock,
}

/// Current state of the worker-owned toggles (None = no such radio).
#[derive(Clone, Copy, Default, Debug)]
pub struct QuickState {
    pub wifi: Option<bool>,
    pub bluetooth: Option<bool>,
    pub dark: bool,
}

/// Radio handles, re-enumerated now and then (adapters come and go).
#[derive(Default)]
pub struct Radios {
    list: Vec<Radio>,
    refreshed: Option<Instant>,
    access: Option<bool>,
}

impl Radios {
    fn refresh(&mut self) {
        let stale = self.refreshed.is_none_or(|t| t.elapsed() > Duration::from_secs(10));
        if !stale {
            return;
        }
        self.refreshed = Some(Instant::now());
        if self.access.is_none() {
            let ok = Radio::RequestAccessAsync().and_then(|op| op.join()).ok() == Some(RadioAccessStatus::Allowed);
            self.access = Some(ok);
        }
        self.list = Radio::GetRadiosAsync()
            .and_then(|op| op.join())
            .map(|v| v.into_iter().collect())
            .unwrap_or_default();
    }

    fn find(&mut self, kind: RadioKind) -> Option<&Radio> {
        self.refresh();
        self.list.iter().find(|r| r.Kind().ok() == Some(kind))
    }

    fn state(&mut self, kind: RadioKind) -> Option<bool> {
        let r = self.find(kind)?;
        match r.State().ok()? {
            RadioState::On => Some(true),
            RadioState::Off => Some(false),
            // Disabled = turned off in Device Manager or by airplane mode.
            _ => None,
        }
    }

    fn set(&mut self, kind: RadioKind, on: bool) -> Result<()> {
        let Some(r) = self.find(kind) else { return Ok(()) };
        let st = if on { RadioState::On } else { RadioState::Off };
        r.SetStateAsync(st)?.join()?;
        Ok(())
    }

    pub fn read(&mut self) -> QuickState {
        QuickState {
            wifi: self.state(RadioKind::WiFi),
            bluetooth: self.state(RadioKind::Bluetooth),
            dark: dark_mode(),
        }
    }

    /// Flips a worker-owned toggle (Wi-Fi, Bluetooth, dark mode).
    pub fn toggle(&mut self, t: Toggle) -> Result<()> {
        match t {
            Toggle::Wifi => {
                let on = self.state(RadioKind::WiFi).unwrap_or(false);
                self.set(RadioKind::WiFi, !on)
            }
            Toggle::Bluetooth => {
                let on = self.state(RadioKind::Bluetooth).unwrap_or(false);
                self.set(RadioKind::Bluetooth, !on)
            }
            Toggle::Dark => {
                set_dark_mode(!dark_mode());
                Ok(())
            }
            Toggle::Awake | Toggle::Lock => Ok(()),
        }
    }
}

const PERSONALIZE: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");

pub fn dark_mode() -> bool {
    let mut v = 1u32;
    let mut len = 4u32;
    unsafe {
        let _ = RegGetValueW(
            HKEY_CURRENT_USER,
            PERSONALIZE,
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut len),
        );
    }
    v == 0
}

/// Switches apps and the taskbar between dark and light, like Settings does.
pub fn set_dark_mode(dark: bool) {
    let v: u32 = if dark { 0 } else { 1 };
    unsafe {
        for name in [w!("AppsUseLightTheme"), w!("SystemUsesLightTheme")] {
            let _ = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                PERSONALIZE,
                name,
                REG_DWORD.0,
                Some(&v as *const u32 as *const _),
                4,
            );
        }
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(w!("ImmersiveColorSet").as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            200,
            None,
        );
    }
}

/// Keeps the PC and display awake while `on`. Must be called on a
/// long-lived thread (the UI thread): the request ends with the thread.
pub fn keep_awake(on: bool) {
    unsafe {
        let flags = if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED } else { ES_CONTINUOUS };
        SetThreadExecutionState(flags);
    }
}

pub fn lock() {
    unsafe {
        let _ = LockWorkStation();
    }
}

#[cfg(test)]
mod tests {
    /// Reads (never changes) the live radio, theme and per-app volume state.
    /// `cargo test --release live_state -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_state() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let mut r = super::Radios::default();
        println!("quick: {:?} access={:?}", r.read(), r.access);
        let audio = crate::sensors::Audio::new().unwrap();
        for a in audio.app_volumes() {
            println!("app: {} vol={:.2} muted={} active={}", crate::worker::pretty_app(&a.path), a.volume, a.muted, a.active);
        }
    }
}
