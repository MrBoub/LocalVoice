//! Entry point. All logic lives in the `localvoice` library crate.

use localvoice::protocol;

const USAGE: &str = "\
Gebruik:
  LocalVoice --loopback   Microfoon -> eigen headset (M1-test, meet de latency)
  LocalVoice --version    Versie tonen";

fn main() {
    let version = env!("CARGO_PKG_VERSION");
    let arg = std::env::args().nth(1).unwrap_or_default();
    match arg.as_str() {
        "--version" | "-V" => println!("LocalVoice {version}"),
        "--loopback" => loopback(),
        _ => {
            println!("LocalVoice {version}");
            println!(
                "UDP-poort {}, {} Hz mono, frames van {} ms ({} samples)\n",
                protocol::PORT,
                protocol::SAMPLE_RATE,
                protocol::FRAME_MS,
                protocol::FRAME_SAMPLES
            );
            println!("{USAGE}");
        }
    }
}

#[cfg(windows)]
fn loopback() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::core::BOOL;
    use windows::Win32::System::Console::SetConsoleCtrlHandler;

    static STOP: AtomicBool = AtomicBool::new(false);
    unsafe extern "system" fn on_ctrl(_: u32) -> BOOL {
        STOP.store(true, Ordering::Relaxed);
        BOOL::from(true)
    }
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(on_ctrl), true);
    }
    if let Err(e) = localvoice::audio::loopback::run(&STOP) {
        eprintln!("Fout: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn loopback() {
    eprintln!("--loopback werkt alleen op Windows (WASAPI).");
    std::process::exit(1);
}
