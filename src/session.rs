//! M2: a voice session with one peer at a fixed address (no discovery or
//! encryption yet — those arrive in M3/M4).
//!
//! ```text
//! capture thread : mic -> mono -> 5 ms frames -> UDP send_to(peer)
//! rx thread      : UDP recv_from -> parse -> SPSC ring of packets
//! render thread  : ring -> Playout (jitter buffer + drift resampler) -> headset
//! main thread    : prints statistics once per second
//! ```
//!
//! Sending happens directly on the capture thread: a UDP send on a LAN
//! returns in ~10 µs, and an extra TX thread would only add a queue hop.

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use crate::audio::wasapi::{describe, spawn_audio_thread, Direction, MmcssGuard};
use crate::playout::{Playout, SAFETY};
use crate::protocol::{
    decode_audio, encode_audio, Frame, Header, PacketType, AUDIO_PACKET_LEN, FRAME_SAMPLES, PORT,
    SAMPLE_RATE,
};

#[derive(Clone, Copy)]
struct RxPacket {
    seq: u64,
    remote_period: u16,
    frame: Frame,
}

#[derive(Default)]
struct Stats {
    sent: AtomicU64,
    send_errors: AtomicU64,
    received: AtomicU64,
    foreign: AtomicU64,
    ring_full: AtomicU64,
    // Written by the render thread.
    trough: AtomicU32,
    target: AtomicU32,
    avg_fill: AtomicU32,
    padding: AtomicU32,
    remote_period: AtomicU32,
    ppm_x10: AtomicI64,
    eff_ppm_x10: AtomicI64,
    underruns: AtomicU64,
    concealed: AtomicU64,
    skipped: AtomicU64,
    late: AtomicU64,
    resets: AtomicU64,
}

fn ms(samples: u32) -> f32 {
    samples as f32 * 1000.0 / SAMPLE_RATE as f32
}

pub fn run(peer: SocketAddr, stop: &'static AtomicBool) -> Result<(), String> {
    let socket = UdpSocket::bind(("0.0.0.0", PORT))
        .map_err(|e| format!("kan UDP-poort {PORT} niet openen: {e}"))?;
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(|e| e.to_string())?;
    // Note: the clone shares the OS socket, so it must stay blocking (making it
    // non-blocking would also turn the receive loop into a busy spin). A UDP
    // send on a LAN returns immediately anyway.
    let tx_socket = socket.try_clone().map_err(|e| e.to_string())?;

    let stats = Arc::new(Stats::default());
    let (mut pkt_tx, mut pkt_rx) = rtrb::RingBuffer::<RxPacket>::new(128);

    // --- Receive thread ---------------------------------------------------
    let s = stats.clone();
    let rx = thread::Builder::new()
        .name("net-rx".into())
        .spawn(move || {
            let _mmcss = MmcssGuard::pro_audio();
            let mut buf = [0u8; 2048];
            let mut pkt = RxPacket {
                seq: 0,
                remote_period: 0,
                frame: [0; FRAME_SAMPLES],
            };
            while !stop.load(Ordering::Relaxed) {
                let (n, from) = match socket.recv_from(&mut buf) {
                    Ok(r) => r,
                    // Timeout, or Windows reporting an ICMP "port unreachable"
                    // for an earlier send while the peer is not running yet.
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock
                                | ErrorKind::TimedOut
                                | ErrorKind::ConnectionReset
                        ) =>
                    {
                        continue
                    }
                    Err(e) => {
                        eprintln!("ontvangstfout: {e}");
                        continue;
                    }
                };
                if from.ip() != peer.ip() {
                    s.foreign.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let Ok((header, payload)) = Header::parse(&buf[..n]) else {
                    continue;
                };
                if header.kind != PacketType::Audio {
                    continue;
                }
                let Some(period) = decode_audio(payload, &mut pkt.frame) else {
                    continue;
                };
                pkt.seq = header.counter;
                pkt.remote_period = period;
                s.remote_period.store(period as u32, Ordering::Relaxed);
                s.received.fetch_add(1, Ordering::Relaxed);
                if pkt_tx.push(pkt).is_err() {
                    s.ring_full.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .expect("spawn rx thread");

    // --- Capture thread: frame + send ---------------------------------------
    let (cap_tx, cap_rx) = mpsc::channel();
    let s = stats.clone();
    let capture = spawn_audio_thread(Direction::Capture, cap_tx, move |ep| {
        let period = ep.info.period_frames.min(u16::MAX as u32) as u16;
        let mut frame: Frame = [0; FRAME_SAMPLES];
        let mut filled = 0usize;
        let mut seq = 0u64;
        let mut packet = [0u8; AUDIO_PACKET_LEN];
        ep.run_capture(stop, |mut mono| {
            while !mono.is_empty() {
                let n = (FRAME_SAMPLES - filled).min(mono.len());
                frame[filled..filled + n].copy_from_slice(&mono[..n]);
                filled += n;
                mono = &mono[n..];
                if filled == FRAME_SAMPLES {
                    encode_audio(seq, period, &frame, &mut packet);
                    match tx_socket.send_to(&packet, peer) {
                        Ok(_) => s.sent.fetch_add(1, Ordering::Relaxed),
                        Err(_) => s.send_errors.fetch_add(1, Ordering::Relaxed),
                    };
                    seq += 1;
                    filled = 0;
                }
            }
        })
    });
    let cap_info = cap_rx
        .recv()
        .map_err(|_| "capture-thread gestopt".to_string())??;
    describe("Microfoon", &cap_info);

    // --- Render thread: playout ---------------------------------------------
    let (ren_tx, ren_rx) = mpsc::channel();
    let s = stats.clone();
    let render = spawn_audio_thread(Direction::Render, ren_tx, move |ep| {
        let render_period = ep.info.period_frames as usize;
        let mut playout = Playout::new();
        playout.set_render_period(render_period);
        let mut avg_fill = 0.0f32;
        ep.run_render(stop, |out, padding| {
            while let Ok(p) = pkt_rx.pop() {
                playout.push(p.seq, p.remote_period as usize, &p.frame);
            }
            // Keep the device queue at one period plus a small margin: enough
            // to survive until the next event, no more.
            let want = (render_period + SAFETY)
                .saturating_sub(padding as usize)
                .min(out.len());
            if want == 0 {
                return 0;
            }
            playout.render(&mut out[..want]);

            let fill = playout.fill() as f32;
            avg_fill += (fill - avg_fill) * 0.02;
            let st = &playout.stats;
            s.trough.store(st.trough as u32, Ordering::Relaxed);
            s.target.store(st.target as u32, Ordering::Relaxed);
            s.avg_fill.store(avg_fill as u32, Ordering::Relaxed);
            s.padding.store(padding, Ordering::Relaxed);
            s.ppm_x10.store((st.ppm * 10.0) as i64, Ordering::Relaxed);
            s.eff_ppm_x10
                .store((st.effective_ppm() * 10.0) as i64, Ordering::Relaxed);
            s.underruns.store(st.underruns, Ordering::Relaxed);
            s.concealed.store(st.concealed, Ordering::Relaxed);
            s.skipped.store(st.skipped_frames, Ordering::Relaxed);
            s.late.store(playout.jb.stats.late, Ordering::Relaxed);
            s.resets.store(playout.jb.stats.resets, Ordering::Relaxed);
            want
        })
    });
    let ren_info = ren_rx
        .recv()
        .map_err(|_| "render-thread gestopt".to_string())??;
    describe("Headset ", &ren_info);

    println!("\nVerbinding met {peer} (UDP {PORT}). Ctrl+C om te stoppen.");
    println!("latency = capture-periode ander + buffer (gem.) + render-wachtrij; excl. ADC/DAC (~1-3 ms)\n");

    let mut last_rx = 0;
    let mut last_tx = 0;
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_secs(1));
        let rx_now = stats.received.load(Ordering::Relaxed);
        let tx_now = stats.sent.load(Ordering::Relaxed);
        let (rx_rate, tx_rate) = (rx_now - last_rx, tx_now - last_tx);
        (last_rx, last_tx) = (rx_now, tx_now);
        if rx_rate == 0 {
            println!(
                "verzonden {tx_rate}/s, nog niets ontvangen van {} ...",
                peer.ip()
            );
        } else {
            let remote = ms(stats.remote_period.load(Ordering::Relaxed));
            let fill = ms(stats.avg_fill.load(Ordering::Relaxed));
            let queue = ms(stats.padding.load(Ordering::Relaxed));
            println!(
                "latency ~{:5.1} ms | buffer {:4.1} ms (dal {:4.1}, doel {:4.1}) | klok {:+6.1} ppm (totaal {:+6.1}) | rx {rx_rate}/s tx {tx_rate}/s | underruns {} verlies {} laat {} skips {} resets {}",
                remote + fill + queue,
                fill,
                ms(stats.trough.load(Ordering::Relaxed)),
                ms(stats.target.load(Ordering::Relaxed)),
                stats.ppm_x10.load(Ordering::Relaxed) as f32 / 10.0,
                stats.eff_ppm_x10.load(Ordering::Relaxed) as f32 / 10.0,
                stats.underruns.load(Ordering::Relaxed),
                stats.concealed.load(Ordering::Relaxed),
                stats.late.load(Ordering::Relaxed),
                stats.skipped.load(Ordering::Relaxed),
                stats.resets.load(Ordering::Relaxed),
            );
        }
        if capture.is_finished() || render.is_finished() {
            stop.store(true, Ordering::Relaxed);
        }
    }
    let _ = capture.join();
    let _ = render.join();
    let _ = rx.join();
    Ok(())
}
