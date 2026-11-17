//! Audio device hot-swap notifications (spec "Apparaten wisselen", D18, M7).
//!
//! [`DeviceWatcher`] registers an `IMMNotificationClient` with the
//! `IMMDeviceEnumerator`; Windows then calls it (on its own threads) when the
//! default device changes or a device appears/disappears. The callbacks only
//! bump an atomic generation counter and hand a small [`DeviceEvent`] to the
//! caller's callback: they never block, take no locks of ours and never call
//! back into the enumerator (both forbidden by the docs:
//! <https://learn.microsoft.com/windows/win32/api/mmdeviceapi/nn-mmdeviceapi-immnotificationclient>).
//!
//! Typical use: the audio threads remember `generation()` when they open their
//! stream and reopen when it changes (or when WASAPI reports
//! `AUDCLNT_E_DEVICE_INVALIDATED`), throttled to 1x/s by the caller.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use windows::core::{implement, Result, PCWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, DEVICE_STATE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

use crate::audio::wasapi::Direction;

/// Something changed that may require reopening a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceEvent {
    /// The default device for `flow` (role eConsole, D11) changed. `device_id`
    /// is `None` when there is no default device any more.
    DefaultChanged {
        flow: Direction,
        device_id: Option<String>,
    },
    /// A device changed state (`DEVICE_STATE_ACTIVE` = 1, `DISABLED` = 2,
    /// `NOTPRESENT` = 4, `UNPLUGGED` = 8). Compare `device_id` with
    /// `Endpoint::device_id` to see whether it is ours.
    StateChanged { device_id: String, state: u32 },
    /// A device was added to the system.
    Added { device_id: String },
    /// A device was removed from the system.
    Removed { device_id: String },
}

type Callback = Box<dyn Fn(DeviceEvent) + Send + Sync>;

#[implement(IMMNotificationClient)]
struct Client {
    generation: Arc<AtomicU32>,
    on_event: Callback,
}

impl Client {
    fn emit(&self, ev: DeviceEvent, bump: bool) {
        if bump {
            self.generation.fetch_add(1, Ordering::Release);
        }
        (self.on_event)(ev);
    }
}

fn id_string(p: &PCWSTR) -> Option<String> {
    if p.is_null() {
        None
    } else {
        // SAFETY: Windows passes a valid NUL-terminated string for the
        // duration of the callback.
        unsafe { p.to_string().ok() }
    }
}

/// Maps a default-device change to the flow we care about: only role
/// eConsole (D11) and flows eCapture/eRender (not eAll).
fn default_change_flow(flow: EDataFlow, role: ERole) -> Option<Direction> {
    if role != eConsole {
        return None;
    }
    if flow == eCapture {
        Some(Direction::Capture)
    } else if flow == eRender {
        Some(Direction::Render)
    } else {
        None
    }
}

// The `#[implement]` macro generates `Client_Impl`; the interface trait is
// implemented on that type (windows-rs >= 0.58).
#[allow(non_snake_case)]
impl IMMNotificationClient_Impl for Client_Impl {
    fn OnDeviceStateChanged(&self, pwstrdeviceid: &PCWSTR, dwnewstate: DEVICE_STATE) -> Result<()> {
        if let Some(device_id) = id_string(pwstrdeviceid) {
            self.emit(
                DeviceEvent::StateChanged {
                    device_id,
                    state: dwnewstate.0,
                },
                true,
            );
        }
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> Result<()> {
        if let Some(device_id) = id_string(pwstrdeviceid) {
            // Adding a device alone never invalidates our stream; if it
            // becomes the default, OnDefaultDeviceChanged follows.
            self.emit(DeviceEvent::Added { device_id }, false);
        }
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> Result<()> {
        if let Some(device_id) = id_string(pwstrdeviceid) {
            self.emit(DeviceEvent::Removed { device_id }, true);
        }
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> Result<()> {
        if let Some(flow) = default_change_flow(flow, role) {
            let device_id = id_string(pwstrdefaultdeviceid);
            self.emit(DeviceEvent::DefaultChanged { flow, device_id }, true);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _pwstrdeviceid: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
        // Fires very often (volume, names, ...); not interesting here.
        Ok(())
    }
}

/// Keeps an `IMMNotificationClient` registered; unregisters on drop.
///
/// Create and drop it on a thread with COM initialised (e.g. under a
/// `wasapi::ComGuard`, MTA). The callback runs on Windows' notification
/// threads, possibly concurrently: it must be cheap and must not block
/// (sending on an `std::sync::mpsc::Sender` is fine).
pub struct DeviceWatcher {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    generation: Arc<AtomicU32>,
}

impl DeviceWatcher {
    /// Registers the notification client. `on_event` receives every
    /// [`DeviceEvent`]; pass `|_| {}` to rely on [`Self::generation`] only.
    pub fn new(on_event: impl Fn(DeviceEvent) + Send + Sync + 'static) -> Result<Self> {
        let generation = Arc::new(AtomicU32::new(0));
        let client: IMMNotificationClient = Client {
            generation: generation.clone(),
            on_event: Box::new(on_event),
        }
        .into();
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            enumerator.RegisterEndpointNotificationCallback(&client)?;
            Ok(DeviceWatcher {
                enumerator,
                client,
                generation,
            })
        }
    }

    /// Convenience: forward all events to an mpsc channel.
    pub fn with_channel(tx: std::sync::mpsc::Sender<DeviceEvent>) -> Result<Self> {
        Self::new(move |ev| {
            let _ = tx.send(ev);
        })
    }

    /// Counter bumped on every default-device change, state change and
    /// removal. Cheap to poll from any thread.
    pub fn generation(&self) -> u32 {
        self.generation.load(Ordering::Acquire)
    }

    /// Shared handle to the counter, for threads that do not own the watcher.
    pub fn generation_handle(&self) -> Arc<AtomicU32> {
        self.generation.clone()
    }
}

impl Drop for DeviceWatcher {
    fn drop(&mut self) {
        // Must not be called from inside a callback (it would deadlock); the
        // watcher is never dropped from there.
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.client);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::{eAll, eCommunications, eMultimedia};

    #[test]
    fn only_console_role_and_real_flows() {
        assert_eq!(
            default_change_flow(eCapture, eConsole),
            Some(Direction::Capture)
        );
        assert_eq!(
            default_change_flow(eRender, eConsole),
            Some(Direction::Render)
        );
        assert_eq!(default_change_flow(eAll, eConsole), None);
        assert_eq!(default_change_flow(eRender, eMultimedia), None);
        assert_eq!(default_change_flow(eCapture, eCommunications), None);
    }

    /// Needs the Windows audio service; the CI runner may not have it.
    #[test]
    #[ignore]
    fn register_and_unregister() {
        let _com = crate::audio::wasapi::ComGuard::new().unwrap();
        let w = DeviceWatcher::new(|_| {}).unwrap();
        assert_eq!(w.generation(), 0);
        drop(w);
    }
}
