//! Sleep/resume and network-change notifications for the link state
//! machine's `on_network_change` (spec "Netwerk": "Bij resume of een
//! adreswijziging worden de sockets opnieuw gebonden en wordt er een nieuwe
//! handshake gedaan"; Edge Cases; D18).
//!
//! No window is needed:
//! * `PowerRegisterSuspendResumeNotification(DEVICE_NOTIFY_CALLBACK)`
//!   <https://learn.microsoft.com/windows/win32/api/powerbase/nf-powerbase-powerregistersuspendresumenotification>
//! * `NotifyIpInterfaceChange` (interface up/down/parameters)
//!   <https://learn.microsoft.com/windows/win32/api/netioapi/nf-netioapi-notifyipinterfacechange>
//! * `NotifyUnicastIpAddressChange` (address added/removed, e.g. DHCP)
//!   <https://learn.microsoft.com/windows/win32/api/netioapi/nf-netioapi-notifyunicastipaddresschange>
//!
//! Callbacks arrive on OS threads (power: a system thread; IP helper: the
//! thread pool), possibly concurrently and in bursts (one link change can
//! produce several interface + address notifications): the caller should
//! debounce, e.g. rebind ~500 ms after the last event.

/// What happened. Every variant means "network state may have changed".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemEvent {
    /// The system is about to sleep (PBT_APMSUSPEND). Optional to act on.
    Suspending,
    /// The system resumed from sleep/hibernate (PBT_APMRESUMEAUTOMATIC, which
    /// is sent on every resume; PBT_APMRESUMESUSPEND is not reported to avoid
    /// a duplicate). Rebind sockets and handshake again.
    Resumed,
    /// An IP interface was added, removed or changed (link up/down, ...).
    IpInterfaceChanged,
    /// A unicast IP address was added, removed or changed state.
    IpAddressChanged,
}

/// PBT_APMSUSPEND
const PBT_APMSUSPEND: u32 = 0x4;
/// PBT_APMRESUMEAUTOMATIC
const PBT_APMRESUMEAUTOMATIC: u32 = 0x12;

/// Maps a power-broadcast type (`WM_POWERBROADCAST` wParam / the callback's
/// `Type`) to an event; `None` for types we ignore.
pub fn classify_power_event(kind: u32) -> Option<SystemEvent> {
    match kind {
        PBT_APMSUSPEND => Some(SystemEvent::Suspending),
        PBT_APMRESUMEAUTOMATIC => Some(SystemEvent::Resumed),
        _ => None,
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::sync::Arc;

    use windows::core::Result;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::NetworkManagement::IpHelper::{
        CancelMibChangeNotify2, MibInitialNotification, NotifyIpInterfaceChange,
        NotifyUnicastIpAddressChange, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
        MIB_UNICASTIPADDRESS_ROW,
    };
    use windows::Win32::Networking::WinSock::AF_UNSPEC;
    use windows::Win32::System::Power::{
        PowerRegisterSuspendResumeNotification, PowerUnregisterSuspendResumeNotification,
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY,
    };
    use windows::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;

    type Callback = dyn Fn(SystemEvent) + Send + Sync;

    struct Inner {
        on_event: Box<Callback>,
    }

    unsafe extern "system" fn power_cb(
        ctx: *const c_void,
        kind: u32,
        _setting: *const c_void,
    ) -> u32 {
        if let Some(ev) = classify_power_event(kind) {
            // SAFETY: ctx is the Arc<Inner> pointer leaked in `new` (see Drop).
            let inner = unsafe { &*(ctx as *const Inner) };
            (inner.on_event)(ev);
        }
        0 // ERROR_SUCCESS
    }

    unsafe extern "system" fn iface_cb(
        ctx: *const c_void,
        _row: *const MIB_IPINTERFACE_ROW,
        kind: MIB_NOTIFICATION_TYPE,
    ) {
        if kind != MibInitialNotification {
            // SAFETY: ctx outlives the registration (CancelMibChangeNotify2
            // waits for running callbacks before we free it).
            let inner = unsafe { &*(ctx as *const Inner) };
            (inner.on_event)(SystemEvent::IpInterfaceChanged);
        }
    }

    unsafe extern "system" fn addr_cb(
        ctx: *const c_void,
        _row: *const MIB_UNICASTIPADDRESS_ROW,
        kind: MIB_NOTIFICATION_TYPE,
    ) {
        if kind != MibInitialNotification {
            let inner = unsafe { &*(ctx as *const Inner) };
            (inner.on_event)(SystemEvent::IpAddressChanged);
        }
    }

    /// Keeps the three registrations alive; unregisters on drop.
    pub struct SystemWatcher {
        inner: Arc<Inner>,
        iface: HANDLE,
        addr: HANDLE,
        power: HPOWERNOTIFY,
        // Kept alive for the whole registration: Windows gets a pointer to it.
        _power_params: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
    }

    // SAFETY: the handles are opaque registration tokens usable from any
    // thread; Inner is Send + Sync.
    unsafe impl Send for SystemWatcher {}
    unsafe impl Sync for SystemWatcher {}

    impl SystemWatcher {
        /// Registers for suspend/resume and IP interface/address changes.
        /// `on_event` must be cheap and must not block (sending on an
        /// `mpsc::Sender` is fine). It must not drop the watcher.
        pub fn new(on_event: impl Fn(SystemEvent) + Send + Sync + 'static) -> Result<Self> {
            let inner = Arc::new(Inner {
                on_event: Box::new(on_event),
            });
            let ctx = Arc::as_ptr(&inner) as *const c_void;

            let mut watcher = SystemWatcher {
                inner,
                iface: HANDLE::default(),
                addr: HANDLE::default(),
                power: HPOWERNOTIFY(0),
                _power_params: Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                    Callback: Some(power_cb),
                    Context: ctx as *mut c_void,
                }),
            };
            // From here on, Drop cleans up whatever got registered.
            unsafe {
                NotifyIpInterfaceChange(
                    AF_UNSPEC,
                    Some(iface_cb),
                    Some(ctx),
                    false,
                    &mut watcher.iface,
                )
                .ok()?;
                NotifyUnicastIpAddressChange(
                    AF_UNSPEC,
                    Some(addr_cb),
                    Some(ctx),
                    false,
                    &mut watcher.addr,
                )
                .ok()?;
                let mut reg: *mut c_void = std::ptr::null_mut();
                let params: *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS = &*watcher._power_params;
                PowerRegisterSuspendResumeNotification(
                    DEVICE_NOTIFY_CALLBACK,
                    HANDLE(params as *mut c_void),
                    &mut reg,
                )
                .ok()?;
                watcher.power = HPOWERNOTIFY(reg as isize);
            }
            Ok(watcher)
        }

        /// Convenience: forward all events to an mpsc channel.
        pub fn with_channel(tx: std::sync::mpsc::Sender<SystemEvent>) -> Result<Self> {
            Self::new(move |ev| {
                let _ = tx.send(ev);
            })
        }
    }

    impl Drop for SystemWatcher {
        fn drop(&mut self) {
            unsafe {
                // Both block until in-flight callbacks have returned (so never
                // drop the watcher from inside a callback).
                if !self.iface.is_invalid() {
                    let _ = CancelMibChangeNotify2(self.iface);
                }
                if !self.addr.is_invalid() {
                    let _ = CancelMibChangeNotify2(self.addr);
                }
                if self.power.0 != 0 {
                    let _ = PowerUnregisterSuspendResumeNotification(self.power);
                    // The docs do not promise that a power callback already
                    // in flight has finished when this returns. Leak one
                    // reference to Inner (and the params box) so a late
                    // callback never touches freed memory. One small leak
                    // per watcher; there is one watcher per process.
                    std::mem::forget(Arc::clone(&self.inner));
                    let params = std::mem::replace(
                        &mut self._power_params,
                        Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                            Callback: None,
                            Context: std::ptr::null_mut(),
                        }),
                    );
                    std::mem::forget(params);
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Registers and unregisters for real (no events expected). Ignored on
        /// CI in case the runner lacks powrprof support; run with --ignored.
        #[test]
        #[ignore]
        fn register_and_drop() {
            let w = SystemWatcher::new(|_| {}).expect("register");
            drop(w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_event_mapping() {
        assert_eq!(classify_power_event(0x4), Some(SystemEvent::Suspending));
        assert_eq!(classify_power_event(0x12), Some(SystemEvent::Resumed));
        // PBT_APMRESUMESUSPEND (7) duplicates 0x12; PBT_POWERSETTINGCHANGE ignored.
        assert_eq!(classify_power_event(0x7), None);
        assert_eq!(classify_power_event(0x8013), None);
    }
}
