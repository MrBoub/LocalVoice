//! LocalVoice — near-zero-latency LAN voice between two Windows PCs.
//! See `spec-localvoice.md` for the design.

pub mod audio;
pub mod config;
pub mod jitter;
pub mod playout;
pub mod protocol;
#[cfg(windows)]
pub mod session;
#[cfg(windows)]
pub mod ui;
pub mod ui_model;
