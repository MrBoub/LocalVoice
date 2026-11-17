//! Demo of the M5 UI shell against the mock engine (no audio, no network).
//!
//! ```text
//! cargo run --example ui_demo                # paired: grey -> green, problem every ~44 s
//! cargo run --example ui_demo -- --unpaired  # grey, firewall hint after 10 s, try "Koppelen…"
//! ```
//!
//! Settings are written to `%TEMP%\LocalVoice-demo\config.toml`, never to
//! the real `%APPDATA%\LocalVoice`.

#[cfg(windows)]
fn main() {
    use localvoice::ui_model::MockEngine;
    let unpaired = std::env::args().any(|a| a == "--unpaired");
    let path = std::env::temp_dir()
        .join("LocalVoice-demo")
        .join(localvoice::config::CONFIG_FILE);
    println!("Demo-config: {}", path.display());
    let engine = MockEngine::start(!unpaired);
    if let Err(e) = localvoice::ui::run_ui(engine, path) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("De UI-demo draait alleen op Windows.");
}
