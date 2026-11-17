//! Single-instance guard (spec Edge Cases: "Twee apps starten tegelijk op
//! dezelfde pc → een mutex weigert de tweede instantie en geeft focus aan de
//! eerste").
//!
//! * The first instance creates the named mutex `Local\LocalVoice` and the
//!   auto-reset event `Local\LocalVoice.Show`, and waits on the event (e.g.
//!   in a small thread, or via `MsgWaitForMultipleObjects` in the tray loop).
//! * A second instance finds the mutex already exists
//!   (`ERROR_ALREADY_EXISTS`), calls [`notify_existing`] (which sets the
//!   event and allows the first instance to take the foreground) and exits.
//!
//! `Local\` = per logon session, so two Windows users on one PC each get
//! their own instance. Docs:
//! <https://learn.microsoft.com/windows/win32/api/synchapi/nf-synchapi-createmutexw>,
//! <https://learn.microsoft.com/windows/win32/termserv/kernel-object-namespaces>.

use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE,
    WAIT_OBJECT_0, WIN32_ERROR,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
};
use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};

/// Returned by [`SingleInstance::acquire`] when LocalVoice already runs in
/// this logon session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlreadyRunning;

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalVoice draait al")
    }
}

impl std::error::Error for AlreadyRunning {}

/// Owned kernel handle; closed on drop. Kernel handles may be used from any
/// thread.
struct OwnedHandle(HANDLE);

// SAFETY: a kernel object handle is just an index into the process handle
// table; the objects (mutex, event) are thread-safe.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Held for the lifetime of the first instance; dropping it releases the
/// name (the OS also does that when the process exits or crashes).
pub struct SingleInstance {
    _mutex: Option<OwnedHandle>,
    show: Option<OwnedHandle>,
}

impl SingleInstance {
    /// Claims `Local\LocalVoice`. On `Err(AlreadyRunning)` call
    /// [`notify_existing`] and exit.
    ///
    /// If the OS refuses the mutex for another reason (should not happen),
    /// this returns `Ok` without a guard: running twice is better than not
    /// starting at all.
    pub fn acquire() -> Result<Self, AlreadyRunning> {
        // We never lock the mutex; its existence is the signal. Ownership is
        // not needed (and would be thread-affine).
        // Clear last-error first so a stale ERROR_ALREADY_EXISTS cannot leak in.
        unsafe { SetLastError(WIN32_ERROR(0)) };
        let mutex = unsafe { CreateMutexW(None, false, w!("Local\\LocalVoice")) };
        let last = unsafe { GetLastError() };
        let mutex = match mutex {
            Ok(h) => {
                let h = OwnedHandle(h);
                if last == ERROR_ALREADY_EXISTS {
                    return Err(AlreadyRunning);
                }
                Some(h)
            }
            // Exists but was created with a DACL we cannot open (e.g. an
            // elevated instance): still "already running".
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => return Err(AlreadyRunning),
            Err(_) => None,
        };
        // Auto-reset event, initially unsignalled.
        let show = unsafe { CreateEventW(None, false, false, w!("Local\\LocalVoice.Show")) }
            .ok()
            .map(OwnedHandle);
        Ok(SingleInstance {
            _mutex: mutex,
            show,
        })
    }

    /// Waits up to `timeout` for a second instance's [`notify_existing`].
    /// Returns true if one arrived (then show/focus the settings window).
    /// Safe to call from a dedicated thread (share `SingleInstance` via Arc).
    pub fn wait_show_request(&self, timeout: Duration) -> bool {
        let Some(show) = &self.show else {
            std::thread::sleep(timeout);
            return false;
        };
        let ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
        unsafe { WaitForSingleObject(show.0, ms) == WAIT_OBJECT_0 }
    }

    /// Raw handle of the auto-reset show event, for
    /// `MsgWaitForMultipleObjects` in a message loop. Valid while `self`
    /// lives; do not close it.
    pub fn show_event(&self) -> Option<HANDLE> {
        self.show.as_ref().map(|h| h.0)
    }
}

/// Asks the running instance to show itself. Returns false if no instance
/// was found (it may be exiting). Also grants it permission to call
/// `SetForegroundWindow`, which Windows would otherwise refuse because the
/// first instance is not the foreground process.
pub fn notify_existing() -> bool {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        match OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\LocalVoice.Show")) {
            Ok(h) => {
                let h = OwnedHandle(h);
                SetEvent(h.0).is_ok()
            }
            Err(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Named kernel objects work within one process too, so this exercises
    /// the real API on the Windows CI runner.
    #[test]
    fn second_acquire_is_refused_and_notify_reaches_first() {
        let first = SingleInstance::acquire().expect("first instance");
        assert_eq!(SingleInstance::acquire().err(), Some(AlreadyRunning));
        assert!(!first.wait_show_request(Duration::from_millis(0)));
        assert!(notify_existing());
        assert!(first.wait_show_request(Duration::from_millis(1000)));
        // Auto-reset: consumed.
        assert!(!first.wait_show_request(Duration::from_millis(0)));
        drop(first);
        // Name released: can be acquired again.
        let again = SingleInstance::acquire().expect("after drop");
        drop(again);
    }
}
