//! Runs a recording through the noise gate, to measure what gets through:
//! `gate in.raw out.raw part.raw [short_clicks]` (raw 48 kHz mono s16):
//! decides on `in.raw`, applies that to `part.raw`, e.g. only the voice or
//! only the keyboard of a mix.

use localvoice::gate::Gate;

fn read(path: &str) -> Vec<i16> {
    std::fs::read(path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (raw, mut out) = (read(&args[0]), read(&args[2]));
    let mut gate = Gate::new(48_000);
    gate.set_short_clicks(args.get(3).is_some_and(|a| a == "short_clicks"));
    gate.process_part(&raw, &mut out);
    let bytes: Vec<u8> = out.iter().flat_map(|s| s.to_le_bytes()).collect();
    std::fs::write(&args[1], bytes).unwrap();
}
