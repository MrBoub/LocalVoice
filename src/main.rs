//! `LocalVoice.exe`: the tray app. GUI subsystem in release builds, so no
//! console window opens. For diagnostics use `LocalVoiceCli.exe`.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    localvoice::cli::main();
}
