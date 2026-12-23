//! Command-line entry shared by both executables:
//! * `LocalVoice.exe`    – GUI subsystem (tray app, no console window)
//! * `LocalVoiceCli.exe` – console subsystem (`--selftest`, `--console`, ...)

const USAGE: &str = "\
Gebruik:
  LocalVoice                Tray-app (normaal gebruik)
De diagnosemodi hieronder het liefst met LocalVoiceCli.exe (gewone console-app):
  LocalVoice --console      Zelfde engine zonder venster, statistieken in de terminal
             [--pair]       ... en meteen koppelen (op beide pc's tegelijk starten)
  LocalVoice --loopback     Microfoon -> eigen headset (latency-test)
  LocalVoice --selftest     Zelftest: twee volledige engines met gesimuleerde
             [--long]       geluidskaarten en netwerk (geen headset nodig)
  LocalVoice --model        Latency-model (gesimuleerde tijd, deterministisch)
  LocalVoice --version";

/// Used by the app itself, see `platform::crash`.
pub(crate) const RESTART_ARG: &str = "--herstart";

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    main_with(&args);
}

/// Runs the program with explicit arguments (without the program name).
pub fn main_with(args: &[String]) {
    let has = |f: &str| args.iter().any(|a| a == f);
    let mode = args.first().map(String::as_str).unwrap_or("");
    if mode.starts_with("--") && mode != "--tray" && mode != RESTART_ARG {
        // GUI-subsystem exe started from a terminal: borrow its console.
        platform::attach_console();
    }
    match mode {
        "" | "--tray" => platform::tray(false),
        RESTART_ARG => platform::tray(true),
        "--version" | "-V" => println!("LocalVoice {}", crate::VERSION),
        "--selftest" => selftest(has("--long")),
        "--model" => model(),
        "--loopback" => platform::loopback(),
        "--console" => platform::console(has("--pair")),
        _ => {
            println!("LocalVoice {}\n\n{USAGE}", crate::VERSION);
            std::process::exit(2);
        }
    }
}

/// Runs the deterministic latency model (see `latency_model.rs`) for the
/// standard configurations; `LOCALVOICE_SCENARIO` filters by name and
/// `LOCALVOICE_SEEDS` (default 1) repeats each with other random seeds and
/// `LOCALVOICE_EXPERIMENTS` (comma-separated keys or `all`) switches
/// experiments on in the receiver's playout.
fn model() {
    use crate::latency_model::{run_seeds, standard_models};
    let only = std::env::var("LOCALVOICE_SCENARIO").unwrap_or_default();
    let seeds = std::env::var("LOCALVOICE_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let experiments = crate::experiments::Experiments::default().with_env_overrides();
    println!("Experimenten: {}", experiments.summary());
    // LOCALVOICE_SWEEP=laat: the late-write sweep instead of the standard set.
    let set = if std::env::var("LOCALVOICE_SWEEP").is_ok_and(|v| v == "laat") {
        crate::latency_model::late_write_sweep()
    } else {
        standard_models()
    };
    for mut c in set.into_iter().filter(|c| c.name.contains(&only)) {
        c.experiments = experiments;
        println!("{}", run_seeds(&c, seeds).line(&c.name));
    }
}

/// Runs the harness scenarios and exits non-zero if any fails.
fn selftest(long: bool) {
    use crate::harness;
    let scale = if long { 5.0 } else { 1.0 };
    println!("LocalVoice zelftest: twee volledige engines, gesimuleerde geluidskaarten, UDP via localhost\n");
    let mut failed = 0;
    let only = std::env::var("LOCALVOICE_SCENARIO").unwrap_or_default();
    for s in harness::standard_scenarios(scale)
        .into_iter()
        .filter(|s| s.name.contains(&only))
    {
        match harness::run(&s) {
            Ok(r) => {
                r.print();
                failed += usize::from(!r.passed());
            }
            Err(e) => {
                println!("── {} : FOUT ({e})", s.name);
                failed += 1;
            }
        }
    }
    // "Rondetijd meten" through the simulated chain (incl. B's ear cup).
    for s in harness::round_trip_scenarios()
        .into_iter()
        .filter(|s| s.name.contains(&only))
    {
        match harness::run_round_trip(&s) {
            Ok(r) => {
                r.print();
                failed += usize::from(!r.passed());
            }
            Err(e) => {
                println!("── rondetijd: {} : FOUT ({e})", s.name);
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
    use std::io::BufRead;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::audio::backend::WasapiBackend;
    use crate::config;
    use crate::crypto::{DpapiKeyStore, Identity};
    use crate::engine::{Engine, EngineConfig, PairingUi};
    use windows::core::BOOL;
    use windows::Win32::System::Console::{
        AttachConsole, SetConsoleCtrlHandler, ATTACH_PARENT_PROCESS,
    };

    static STOP: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn on_ctrl(_: u32) -> BOOL {
        STOP.store(true, Ordering::Relaxed);
        BOOL::from(true)
    }

    pub fn attach_console() {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            let _ = SetConsoleCtrlHandler(Some(on_ctrl), true);
        }
    }

    fn fail(e: String) -> ! {
        eprintln!("Fout: {e}");
        std::process::exit(1);
    }

    pub fn tray(after_crash: bool) {
        if let Err(e) = crate::app::run(after_crash) {
            crate::platform::crash::show_error("LocalVoice kan niet starten", &e);
            fail(e);
        }
    }

    pub fn loopback() {
        if let Err(e) = crate::audio::loopback::run(&STOP) {
            fail(e);
        }
    }

    /// The engine with WASAPI devices and the real config/identity, without UI.
    pub fn console(pair: bool) {
        let path = config::default_path();
        let mut cfg = config::load(&path);
        let keystore = DpapiKeyStore::new(config::default_dir().join("identity.key"));
        let identity =
            Identity::load_or_generate(&keystore).unwrap_or_else(|e| fail(e.to_string()));
        let paired = cfg.paired_peer.as_ref().and_then(|p| p.public_key());
        let backend = WasapiBackend {
            capture_device: cfg.capture_device.clone(),
            render_device: cfg.render_device.clone(),
            low_latency: cfg.low_latency_mode,
            experiments: cfg.experiments,
            ..Default::default()
        };
        let engine_cfg = EngineConfig {
            volume: cfg.volume,
            sensitivity: cfg.sensitivity,
            ..EngineConfig::app(paired)
        };
        let _ = crate::logfile::init(&config::default_dir().join("localvoice.log"));
        crate::logfile::line(format!("LocalVoice {} --console gestart", crate::VERSION));
        #[cfg(windows)]
        match crate::platform::throttling::disable_power_throttling() {
            Ok(msg) => crate::logfile::line(msg),
            Err(e) => crate::logfile::line(e),
        }
        let engine = Engine::start_with(engine_cfg, identity, &backend, cfg.experiments)
            .unwrap_or_else(|e| fail(e));
        engine.set_high_pass(cfg.high_pass);
        engine.set_beacon_targets(crate::platform::net::beacon_targets());
        println!("Experimenten: {}", cfg.experiments.summary());
        let st = engine.state();
        if let Some(e) = &st.audio_error {
            println!("Geen geluid: {e}");
        }
        for (label, info) in [("Microfoon", &st.capture), ("Headset  ", &st.render)] {
            if let Some(i) = info {
                println!("{}", i.describe(label));
                if let Some(n) = &i.notice {
                    println!("    ! {n}");
                }
            }
        }
        println!(
            "\nDeze pc: {}   gekoppeld: {}",
            engine.fingerprint,
            if paired.is_some() { "ja" } else { "nee" }
        );
        if pair || paired.is_none() {
            println!(
                "Koppelen gestart: start op de andere pc ook `LocalVoice --console --pair` (60 s)."
            );
            engine.start_pairing();
        }
        println!("Ctrl+C om te stoppen.\n");

        let mut asked = false;
        while !STOP.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(1));
            let st = engine.state();
            if let (PairingUi::Confirm { code, .. }, false) = (&st.pairing, asked) {
                asked = true;
                println!("\n>>> Koppelcode: {code:04}. Staat op de andere pc dezelfde code? [j/n]");
                let mut line = String::new();
                let _ = std::io::stdin().lock().read_line(&mut line);
                engine.confirm_pairing(line.trim().eq_ignore_ascii_case("j"));
            }
            if st.pairing == PairingUi::Expired {
                println!("Koppelen: tijd verstreken, andere pc niet gevonden.");
                engine.confirm_pairing(false);
            }
            if st.paired_key != cfg.paired_peer.as_ref().and_then(|p| p.public_key()) {
                cfg.paired_peer = st.paired_key.map(|k| config::PairedPeer {
                    public_key_hex: config::encode_hex32(&k),
                    display_name: "andere pc".into(),
                });
                match cfg.save(&path) {
                    Ok(()) => println!("Koppeling opgeslagen in {}", path.display()),
                    Err(e) => println!("Koppeling opslaan mislukt: {e}"),
                }
            }
            let s = engine.snapshot();
            let link = format!("{:?}", st.link);
            if st.firewall_hint {
                println!("[{link}] Andere pc niet gevonden: mogelijk blokkeert de firewall (netwerkprofiel 'Openbaar').");
            } else if s.received == 0 {
                println!("[{link}] zoeken / wachten op audio ...");
            } else {
                println!("[{link}] {}", s.line());
            }
            if !engine.audio_alive() {
                println!("Audio-apparaat weggevallen, opnieuw openen ...");
                backend.clear_error();
                if let Err(e) = engine.restart_audio(&backend) {
                    println!("  mislukt: {e}");
                }
            }
        }
        engine.stop();
    }
}

#[cfg(not(windows))]
mod platform {
    fn unsupported() -> ! {
        eprintln!("Deze modus werkt alleen op Windows. Op andere systemen: --selftest");
        std::process::exit(1);
    }
    pub fn attach_console() {}
    pub fn tray(_after_crash: bool) {
        unsupported()
    }
    pub fn loopback() {
        unsupported()
    }
    pub fn console(_: bool) {
        unsupported()
    }
}
