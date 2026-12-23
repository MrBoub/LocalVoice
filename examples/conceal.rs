//! Runs a recording through the playout with a stuttering delivery, to hear
//! and measure how dropouts sound:
//! `conceal in.raw out.raw <experiments> <seconds between gaps>` (raw 48 kHz
//! mono s16; experiments as in `LOCALVOICE_EXPERIMENTS`, "-" for none; 0:
//! no gaps). Capture 10 ms, render 3 ms, gaps of 0 to 15 ms at random.
//! Prints "gat <sample>" / "sprong <sample>" for every hole that was played
//! and every piece that was dropped, and the average buffer at the end.

use localvoice::playout::Playout;
use localvoice::protocol::FRAME_SAMPLES;

const CAPTURE_MS: usize = 10;
const RENDER_MS: usize = 3;
const LONGEST_GAP_MS: f64 = 15.0;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let raw = std::fs::read(&a[1]).expect("in.raw");
    let pcm: Vec<i16> = raw
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let every_ms: f64 = a[4].parse::<f64>().expect("seconds") * 1000.0;
    let mut experiments = localvoice::experiments::Experiments::default();
    if a[3] != "-" {
        assert!(
            experiments.apply_list(&a[3]).is_empty(),
            "unknown experiment"
        );
    }
    let mut p = Playout::new();
    p.set_experiments(experiments);
    p.set_render_period(RENDER_MS * FRAME_SAMPLES);
    let mut seed = 1u64;
    let mut random = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };

    let mut frames = pcm.as_chunks::<FRAME_SAMPLES>().0.iter().enumerate();
    let mut out = Vec::<i16>::new();
    let mut buf = [0i16; RENDER_MS * FRAME_SAMPLES];
    let (mut held, mut stuck_until) = (0, 0.0);
    let (mut fill, mut renders) = (0usize, 0usize);
    let mut last = p.stats;
    for ms in 1.. {
        if ms % CAPTURE_MS == 0 {
            held += CAPTURE_MS;
            let now = ms as f64;
            if every_ms > 0.0 && random() < CAPTURE_MS as f64 / every_ms {
                stuck_until = now + random() * LONGEST_GAP_MS;
            }
        }
        if ms as f64 >= stuck_until && held > 0 {
            for (seq, f) in frames.by_ref().take(held) {
                p.push(seq as u64, CAPTURE_MS * FRAME_SAMPLES, f);
            }
            held = 0;
            if frames.len() == 0 {
                break;
            }
        }
        if ms % RENDER_MS == 0 {
            p.render(&mut buf);
            if p.stats.underruns > last.underruns {
                println!("gat {}", out.len());
            } else if p.stats.skipped_frames > last.skipped_frames {
                println!("sprong {}", out.len());
            }
            last = p.stats;
            fill += p.fill();
            renders += 1;
            out.extend_from_slice(&buf);
        }
    }
    println!("buffer {:.1} ms", fill as f64 / renders as f64 / 48.0);
    let bytes: Vec<u8> = out.iter().flat_map(|s| s.to_le_bytes()).collect();
    std::fs::write(&a[2], bytes).expect("out.raw");
}
