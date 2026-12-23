//! Runs a recording through the zero-delay noise reduction, to listen to or
//! to measure. Files are raw 48 kHz mono s16 (`ffmpeg -i in.wav -f s16le
//! -ar 48000 -ac 1 in.raw`).
//!
//! `denoise in.raw out.raw`: as the app does.
//! `denoise in.raw out.raw part.raw`: decides on `in.raw`, filters
//! `part.raw`, e.g. only the voice or only the noise of a mix.

use localvoice::denoise::Denoiser;

fn read(path: &str) -> Vec<i16> {
    std::fs::read(path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let raw = read(&args[0]);
    let mut out = read(args.get(2).unwrap_or(&args[0]));
    let mut d = Denoiser::new(48_000);
    for (r, o) in raw.chunks(48).zip(out.chunks_mut(48)) {
        d.process(r, o);
    }
    let bytes: Vec<u8> = out.iter().flat_map(|s| s.to_le_bytes()).collect();
    std::fs::write(&args[1], bytes).unwrap();
}
