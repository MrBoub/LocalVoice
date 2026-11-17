//! Audio I/O. `convert` is portable; the WASAPI backend is Windows-only.

pub mod convert;
pub mod exclusive;

#[cfg(windows)]
pub mod loopback;
#[cfg(windows)]
pub mod wasapi;
