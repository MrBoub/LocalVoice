//! Entry point. All logic lives in the `localvoice` library crate.

use localvoice::protocol;

fn main() {
    let version = env!("CARGO_PKG_VERSION");
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("LocalVoice {version}");
        return;
    }
    println!("LocalVoice {version} (M0 skeleton)");
    println!(
        "UDP port {}, {} Hz mono, {} ms frames ({} samples)",
        protocol::PORT,
        protocol::SAMPLE_RATE,
        protocol::FRAME_MS,
        protocol::FRAME_SAMPLES
    );
}
