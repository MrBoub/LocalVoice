//! Global mute hotkey via `global-hotkey`, which uses `RegisterHotKey`
//! (with `MOD_NOREPEAT`) — no low-level keyboard hook, so no anti-cheat or
//! UIPI trouble (spec "Sneltoets", D21).

use crate::config::Hotkey;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::GlobalHotKeyManager;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// `active_id` value meaning "no hotkey registered".
const NONE: u64 = u64::MAX;

/// Win32 `ERROR_HOTKEY_ALREADY_REGISTERED`.
const ERROR_HOTKEY_ALREADY_REGISTERED: i32 = 1409;

pub(crate) struct Hotkeys {
    manager: Option<GlobalHotKeyManager>,
    current: Option<HotKey>,
    /// Id of the registered hotkey, read by the event callback.
    pub(crate) active_id: Arc<AtomicU64>,
    /// Shown in the tray menu while set (e.g. combination taken).
    pub(crate) error: Option<String>,
}

pub(crate) fn is_active(active: &AtomicU64, id: u32) -> bool {
    active.load(Ordering::Relaxed) == u64::from(id)
}

impl Hotkeys {
    pub(crate) fn new() -> Self {
        let (manager, error) = match GlobalHotKeyManager::new() {
            Ok(m) => (Some(m), None),
            Err(e) => (None, Some(format!("Sneltoetsen niet beschikbaar: {e}"))),
        };
        Hotkeys {
            manager,
            current: None,
            active_id: Arc::new(AtomicU64::new(NONE)),
            error,
        }
    }

    /// Register `hk`, replacing the current one. On failure the previous
    /// hotkey stays active and a Dutch message is returned.
    pub(crate) fn register(&mut self, hk: &Hotkey) -> Result<(), String> {
        let manager = self
            .manager
            .as_ref()
            .ok_or_else(|| "Sneltoetsen zijn niet beschikbaar".to_string())?;
        let new = to_global(hk)?;
        if self.current == Some(new) {
            return Ok(());
        }
        manager.register(new).map_err(|e| describe(hk, e))?;
        if let Some(old) = self.current.replace(new) {
            let _ = manager.unregister(old);
        }
        self.active_id.store(u64::from(new.id()), Ordering::Relaxed);
        Ok(())
    }
}

impl Hotkeys {
    /// While a new hotkey is being recorded, pressing the old one must not
    /// toggle the mute.
    pub(crate) fn pause(&self, on: bool) {
        let id = match self.current {
            Some(hk) if !on => u64::from(hk.id()),
            _ => NONE,
        };
        self.active_id.store(id, Ordering::Relaxed);
    }
}

/// Is this virtual key held down right now?
pub(crate) fn key_down(vk: u16) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: no pointers; the top bit is "down now".
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}

fn to_global(hk: &Hotkey) -> Result<HotKey, String> {
    let mut mods = Modifiers::empty();
    for (on, m) in [
        (hk.ctrl, Modifiers::CONTROL),
        (hk.alt, Modifiers::ALT),
        (hk.shift, Modifiers::SHIFT),
        (hk.win, Modifiers::META), // maps to MOD_WIN
    ] {
        if on {
            mods |= m;
        }
    }
    let code = Code::from_str(&hk.key.w3c_code())
        .map_err(|_| format!("Toets {} wordt niet ondersteund", hk.key))?;
    Ok(HotKey::new((!mods.is_empty()).then_some(mods), code))
}

fn describe(hk: &Hotkey, e: global_hotkey::Error) -> String {
    let taken = match &e {
        global_hotkey::Error::AlreadyRegistered(_) => true,
        global_hotkey::Error::OsError(io) => {
            io.raw_os_error() == Some(ERROR_HOTKEY_ALREADY_REGISTERED)
        }
        _ => false,
    };
    if taken {
        format!("Sneltoets {hk} is al in gebruik door een ander programma")
    } else {
        format!("Sneltoets {hk} kon niet worden ingesteld ({e})")
    }
}
