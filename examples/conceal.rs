//! Runs a recording through the playout with holes in the delivery, to hear
//! and measure experiment `conceal_pitch`:
//! `conceal in.raw out.raw off|on|none` (raw 48 kHz mono s16; `none`: no
//! holes). Prints the sample position and length of every hole played.

use localvoice::playout::Playout;
use localvoice::protocol::{Frame, FRAME_SAMPLES};

const PERIOD_MS: usize = 3;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let raw = std::fs::read(&a[1]).expect("in.raw");
    let pcm: Vec<i16> = raw
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let mut p = Playout::new();
    p.set_experiments(localvoice::experiments::Experiments {
        // Forget holes quickly, so that every one of them is really played.
        stat_headroom: true,
        conceal_pitch: a[3] == "on",
        ..Default::default()
    });
    p.set_render_period(PERIOD_MS * FRAME_SAMPLES);
    let mut frames = pcm.chunks_exact(FRAME_SAMPLES).enumerate().peekable();
    let (mut out, mut held) = (Vec::<i16>::new(), 0);
    let mut buf = [0i16; PERIOD_MS * FRAME_SAMPLES];
    let mut n = 0;
    while frames.peek().is_some() {
        // Every 40.1 s ... a hole each time the reserve has gone again.
        let gap = a[3] != "none" && n % 13_367 >= 13_355;
        held += PERIOD_MS;
        if !gap {
            for (seq, f) in frames.by_ref().take(held) {
                let f: &Frame = f.try_into().unwrap();
                p.push(seq as u64, PERIOD_MS * FRAME_SAMPLES, f);
            }
            held = 0;
        }
        let before = p.stats.underruns;
        p.render(&mut buf);
        if p.stats.underruns > before {
            println!("{}", out.len());
        }
        out.extend_from_slice(&buf);
        n += 1;
    }
    let bytes: Vec<u8> = out.iter().flat_map(|s| s.to_le_bytes()).collect();
    std::fs::write(&a[2], bytes).expect("out.raw");
}
