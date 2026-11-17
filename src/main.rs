//! Entry point. All logic lives in the `localvoice` library crate.

use localvoice::protocol;

const USAGE: &str = "\
Gebruik:
  LocalVoice --peer <ip>  Praat met de pc op <ip> (M2-test; start op beide pc's)
                          --peer 127.0.0.1 = jezelf horen via het netwerkpad
  LocalVoice --loopback   Microfoon -> eigen headset (M1-test)
  LocalVoice --selftest   Zelftest met gesimuleerde geluidskaarten en netwerk
                          (geen headset nodig; [--long] voor 60 s per scenario)
  LocalVoice --version    Versie tonen";

fn main() {
    let version = env!("CARGO_PKG_VERSION");
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str).unwrap_or_default() {
        "--version" | "-V" => println!("LocalVoice {version}"),
        "--loopback" => platform::loopback(),
        "--selftest" => selftest(args.iter().any(|a| a == "--long")),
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

/// Runs the harness scenarios and exits non-zero if any fails.
fn selftest(long: bool) {
    use localvoice::harness;
    let scale = if long { 4.0 } else { 1.0 };
    println!("LocalVoice zelftest: twee volledige sessies, gesimuleerde geluidskaarten, UDP via localhost\n");
    let mut failed = 0;
    for s in harness::standard_scenarios(scale) {
        match harness::run(&s) {
            Ok(r) => {
                r.print();
                if !r.passed() {
                    failed += 1;
                }
            }
            Err(e) => {
                println!("── {} : FOUT ({e})", s.name);
                failed += 1;
            }
        }
    }
    if failed > 0 {
        println!("\n{failed} scenario('s) gefaald");
        std::process::exit(1);
    }
    println!("\nAlle scenario's OK");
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
        use localvoice::audio::backend::WasapiBackend;
        use localvoice::protocol::PORT;
        use localvoice::session::{Session, SessionConfig};
        use std::time::Duration;

        install_ctrl_c();
        let cfg = SessionConfig {
            bind: ([0, 0, 0, 0], PORT).into(),
            peer,
        };
        let session = match Session::start(cfg, &WasapiBackend) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Fout: {e}");
                std::process::exit(1);
            }
        };
        println!("{}", session.capture.describe("Microfoon"));
        println!("{}", session.render.describe("Headset "));
        println!("\nVerbinding met {peer} (UDP {PORT}). Ctrl+C om te stoppen.");
        println!("latency = capture-periode ander + buffer (gem.) + render-wachtrij; excl. ADC/DAC (~1-3 ms)\n");
        let (mut last_rx, mut last_tx) = (0, 0);
        while !STOP.load(Ordering::Relaxed) && session.is_alive() {
            std::thread::sleep(Duration::from_secs(1));
            let s = session.snapshot();
            let (rx, tx) = (s.received - last_rx, s.sent - last_tx);
            (last_rx, last_tx) = (s.received, s.sent);
            if rx == 0 {
                println!(
                    "verzonden {tx}/s, nog niets ontvangen van {} ...",
                    peer.ip()
                );
            } else {
                println!("{} | rx {rx}/s tx {tx}/s", s.line());
            }
        }
        session.stop();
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
