//! LocalVoice — near-zero-latency LAN voice between two Windows PCs.
//! See `spec-localvoice.md` for the design.

#[cfg(windows)]
pub mod app;
pub mod audio;
pub mod cli;
pub mod config;
pub mod crypto;
pub mod engine;
pub mod experiments;
pub mod gate;
pub mod harness;
pub mod jitter;
pub mod latency_model;
pub mod link;
pub mod logfile;
pub mod measure;
pub mod platform;
pub mod playout;
pub mod protocol;
pub mod remote;
pub mod roundtrip;
#[cfg(windows)]
pub mod ui;
pub mod ui_model;
