//! LocalVoice — near-zero-latency LAN voice between two Windows PCs.
//! See `spec-localvoice.md` for the design.

pub mod audio;
pub mod config;
pub mod crypto;
pub mod engine;
pub mod gate;
pub mod harness;
pub mod jitter;
pub mod link;
pub mod platform;
pub mod playout;
pub mod protocol;
pub mod session;
#[cfg(windows)]
pub mod ui;
pub mod ui_model;
