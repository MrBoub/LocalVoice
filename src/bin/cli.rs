//! `LocalVoiceCli.exe`: the same program as a normal console application,
//! for `--selftest`, `--console`, `--loopback` (the terminal waits for it and
//! shows its output). Without arguments it prints the usage.

fn main() {
    if std::env::args().len() <= 1 {
        localvoice::cli::main_with(&["--help".to_string()]);
    } else {
        localvoice::cli::main();
    }
}
