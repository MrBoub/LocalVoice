//! Audio I/O. `convert` is portable; the WASAPI backend is Windows-only.

pub mod backend;
pub mod convert;
pub mod exclusive;
pub mod nova;
pub mod resample;
pub mod sim;

#[cfg(windows)]
pub mod loopback;
#[cfg(windows)]
pub mod wasapi;
