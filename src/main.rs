//! Entry point. All logic lives in the `localvoice` library crate.

use localvoice::protocol;

const USAGE: &str = "\
Gebruik:
  LocalVoice --peer <ip>  Praat met de pc op <ip> (M2-test; start op beide pc's)
                          --peer 127.0.0.1 = jezelf horen via het netwerkpad
  LocalVoice --loopback   Microfoon -> eigen headset (M1-test)
  LocalVoice --version    Versie tonen";

fn main() {
    let version = env!("CARGO_PKG_VERSION");
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str).unwrap_or_default() {
        "--version" | "-V" => println!("LocalVoice {version}"),
        "--loopback" => platform::loopback(),
        "--peer" => match args
            .get(1)
            .and_then(|ip| ip.parse::<std::net::IpAddr>().ok())
        {
            Some(ip) => platform::session(std::net::SocketAddr::new(ip, protocol::PORT)),
            None => {
                eprintln!("--peer verwacht een IP-adres, bv. --peer 192.168.1.23\n\n{USAGE}");
                std::process::exit(2);
            }
        },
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
mod platform {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::core::BOOL;
    use windows::Win32::System::Console::SetConsoleCtrlHandler;

    static STOP: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn on_ctrl(_: u32) -> BOOL {
        STOP.store(true, Ordering::Relaxed);
        BOOL::from(true)
    }

    fn install_ctrl_c() {
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(on_ctrl), true);
        }
    }

    fn exit_on_err(r: Result<(), String>) {
        if let Err(e) = r {
            eprintln!("Fout: {e}");
            std::process::exit(1);
        }
    }

    pub fn loopback() {
        install_ctrl_c();
        exit_on_err(localvoice::audio::loopback::run(&STOP));
    }

    pub fn session(peer: std::net::SocketAddr) {
        install_ctrl_c();
        exit_on_err(localvoice::session::run(peer, &STOP));
    }
}

#[cfg(not(windows))]
mod platform {
    fn unsupported() -> ! {
        eprintln!("Audio werkt alleen op Windows (WASAPI).");
        std::process::exit(1);
    }
    pub fn loopback() {
        unsupported()
    }
    pub fn session(_: std::net::SocketAddr) {
        unsupported()
    }
}
