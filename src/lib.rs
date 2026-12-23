//! LocalVoice — near-zero-latency LAN voice between two Windows PCs.
//! See `spec-localvoice.md` for the design.

#[cfg(windows)]
pub mod app;
pub mod audio;
pub mod cli;
pub mod compare;
pub mod conceal;
pub mod config;
pub mod crypto;
pub mod denoise;
pub mod engine;
pub mod experiments;
pub mod filter;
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
pub mod stalls;
pub mod tally;
#[cfg(windows)]
pub mod ui;
pub mod ui_model;

/// "0.1.0+abc1234": crate version plus the CI commit ("dev" for local
/// builds). Shown in the window and compared with the other PC's.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("LV_BUILD"));
