//! Windows platform integration for M7/M8: device hot-swap notifications,
//! autostart, firewall helper, single-instance guard and sleep/network
//! change notifications.
//!
//! The module itself is portable so the pure logic (Run-key formatting,
//! netsh arguments, power-event mapping) is unit tested on every OS; the
//! parts that call Win32 are `#[cfg(windows)]` inside each file.
//! `device_notify` and `instance` are Windows-only as a whole.

pub mod autostart;
#[cfg(windows)]
pub mod crash;
#[cfg(windows)]
pub mod device_notify;
pub mod firewall;
#[cfg(windows)]
pub mod instance;
pub mod net;
pub mod power;
#[cfg(windows)]
pub mod throttling;
