//! M1: microphone → own headset through the same pipeline the network path
//! will use (capture thread → lock-free ring → render thread).
//! Prints pipeline statistics every second so we can see the latency budget.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use super::wasapi::{ComGuard, Direction, Endpoint, EndpointInfo, MmcssGuard, INTERNAL_RATE};

#[derive(Default)]
struct Stats {
    ring_fill: AtomicU32,
    render_padding: AtomicU32,
    underruns: AtomicU64,
    overruns: AtomicU64,
    dropped_full: AtomicU64,
}

fn ms(frames: u32) -> f32 {
    frames as f32 * 1000.0 / INTERNAL_RATE as f32
}

fn describe(label: &str, i: &EndpointInfo) {
    println!(
        "{label}: {}\n    {} Hz, {} ch, {:?}, periode {:.2} ms ({} frames), buffer {} frames, {}",
        i.name,
        i.format.sample_rate,
        i.format.channels,
        i.format.sample,
        i.period_ms(),
        i.period_frames,
        i.buffer_frames,
        if i.low_latency {
            "IAudioClient3 low-latency"
        } else {
            "standaard (autoconvert)"
        },
    );
}

/// Spawns a thread that opens `dir`, reports its info, then runs `body`.
fn spawn_audio_thread<F>(
    dir: Direction,
    info_tx: mpsc::Sender<Result<EndpointInfo, String>>,
    body: F,
) -> thread::JoinHandle<()>
where
    F: FnOnce(&Endpoint) -> windows::core::Result<()> + Send + 'static,
{
    thread::Builder::new()
        .name(format!("{dir:?}").to_lowercase())
        .spawn(move || {
            let result = (|| {
                let _com = ComGuard::new()?;
                let _mmcss = MmcssGuard::pro_audio();
                let ep = Endpoint::open_default(dir)?;
                let _ = info_tx.send(Ok(ep.info.clone()));
                body(&ep)
            })();
            if let Err(e) = result {
                let _ = info_tx.send(Err(format!("{dir:?}: {e}")));
                eprintln!("{dir:?}-thread gestopt: {e}");
            }
        })
        .expect("spawn audio thread")
}

pub fn run(stop: &'static AtomicBool) -> Result<(), String> {
    // 200 ms of headroom; normal operation uses only a few ms of it.
    let (mut producer, mut consumer) = rtrb::RingBuffer::<i16>::new(INTERNAL_RATE as usize / 5);
    let stats = Arc::new(Stats::default());

    // Capture first so we know its period before the render side sizes its target.
    let (cap_tx, cap_rx) = mpsc::channel();
    let s = stats.clone();
    let capture = spawn_audio_thread(Direction::Capture, cap_tx, move |ep| {
        ep.run_capture(stop, |mono| {
            let n = mono.len().min(producer.slots());
            if n < mono.len() {
                s.dropped_full.fetch_add(1, Ordering::Relaxed);
            }
            if let Ok(mut chunk) = producer.write_chunk(n) {
                let (a, b) = chunk.as_mut_slices();
                a.copy_from_slice(&mono[..a.len()]);
                b.copy_from_slice(&mono[a.len()..n]);
                chunk.commit_all();
            }
        })
    });
    let cap_info = cap_rx
        .recv()
        .map_err(|_| "capture-thread gestopt".to_string())??;
    describe("Microfoon", &cap_info);

    let (ren_tx, ren_rx) = mpsc::channel();
    let s = stats.clone();
    let cap_period = cap_info.period_frames as usize;
    let render = spawn_audio_thread(Direction::Render, ren_tx, move |ep| {
        let render_period = ep.info.period_frames as usize;
        // The ring should hold at most ~one capture burst. Well above that the
        // audio is stale (e.g. clock drift piled up) and gets dropped.
        let target = cap_period;
        let max_fill = 2 * cap_period + INTERNAL_RATE as usize / 200; // +5 ms slack
        let mut primed = false;
        ep.run_render(stop, |out, padding| {
            s.render_padding.store(padding, Ordering::Relaxed);
            let mut avail = consumer.slots();
            if avail > max_fill {
                if let Ok(c) = consumer.read_chunk(avail - target) {
                    c.commit_all();
                }
                s.overruns.fetch_add(1, Ordering::Relaxed);
                avail = target;
            }
            primed |= avail > 0;

            let n = avail.min(out.len());
            if let Ok(c) = consumer.read_chunk(n) {
                let (a, b) = c.as_slices();
                out[..a.len()].copy_from_slice(a);
                out[a.len()..n].copy_from_slice(b);
                c.commit_all();
            }
            s.ring_fill
                .store(consumer.slots() as u32, Ordering::Relaxed);

            // Only pad with silence if the device would otherwise run dry
            // before the next event; that is a real underrun.
            let queued = padding as usize + n;
            if queued < render_period {
                let pad_to = render_period.min(out.len());
                out[n..pad_to].fill(0);
                if primed {
                    s.underruns.fetch_add(1, Ordering::Relaxed);
                }
                return pad_to;
            }
            n
        })
    });
    let ren_info = ren_rx
        .recv()
        .map_err(|_| "render-thread gestopt".to_string())??;
    describe("Headset ", &ren_info);

    println!("\nPraat in je microfoon: je hoort jezelf in je headset. Ctrl+C om te stoppen.");
    println!("Geschatte latency = capture-periode + ring + render-buffer (excl. ADC/DAC-hardware, ~1-3 ms)\n");

    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_secs(1));
        let ring = stats.ring_fill.load(Ordering::Relaxed);
        let pad = stats.render_padding.load(Ordering::Relaxed);
        let total = cap_info.period_ms() + ms(ring) + ms(pad);
        println!(
            "latency ~{total:5.1} ms  (capture {:.1} + ring {:4.1} + render {:4.1})  underruns {}  overruns {}  ring-vol {}",
            cap_info.period_ms(),
            ms(ring),
            ms(pad),
            stats.underruns.load(Ordering::Relaxed),
            stats.overruns.load(Ordering::Relaxed),
            stats.dropped_full.load(Ordering::Relaxed),
        );
        if capture.is_finished() || render.is_finished() {
            stop.store(true, Ordering::Relaxed);
        }
    }
    let _ = capture.join();
    let _ = render.join();
    Ok(())
}
