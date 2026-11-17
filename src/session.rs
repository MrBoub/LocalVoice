//! A voice session with one peer at a known address (M2). Discovery and
//! encryption are layered on in M3/M4.
//!
//! ```text
//! capture thread : mic -> mono -> 5 ms frames -> UDP send_to(peer)
//! rx thread      : UDP recv_from -> parse -> SPSC ring of packets
//! render thread  : ring -> Playout (jitter buffer + drift resampler) -> headset
//! ```
//!
//! Portable: the audio devices come from an [`AudioBackend`] (WASAPI in the
//! app, simulated sound cards in the test harness), so the exact same code
//! path is exercised by both.
//!
//! Sending happens directly on the capture thread: a UDP send on a LAN
//! returns in ~10 µs, and an extra TX thread would only add a queue hop.

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::audio::backend::{AudioBackend, StreamInfo};
use crate::playout::{Playout, SAFETY};
use crate::protocol::{
    decode_audio, encode_audio, Frame, Header, PacketType, AUDIO_PACKET_LEN, FRAME_SAMPLES,
    SAMPLE_RATE,
};

#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Local address to bind, e.g. `0.0.0.0:47820` (app) or `127.0.0.1:0` (tests).
    pub bind: SocketAddr,
    /// Where to send audio. Packets are accepted only from this IP.
    pub peer: SocketAddr,
}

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
    remote_period: AtomicU32,
    // Written by the render thread.
    trough: AtomicU32,
    target: AtomicU32,
    avg_fill: AtomicU32,
    padding: AtomicU32,
    ppm_x10: AtomicI64,
    eff_ppm_x10: AtomicI64,
    underruns: AtomicU64,
    concealed: AtomicU64,
    skipped: AtomicU64,
    late: AtomicU64,
    resets: AtomicU64,
}

/// A consistent-enough copy of the session statistics.
#[derive(Debug, Clone, Copy, Default)]
pub struct Snapshot {
    pub sent: u64,
    pub send_errors: u64,
    pub received: u64,
    pub foreign: u64,
    pub ring_full: u64,
    /// Sender's capture period, ms.
    pub remote_period_ms: f32,
    pub trough_ms: f32,
    pub target_ms: f32,
    pub avg_fill_ms: f32,
    /// Render device queue at the last event, ms.
    pub queue_ms: f32,
    pub ppm: f32,
    pub effective_ppm: f32,
    pub underruns: u64,
    pub concealed: u64,
    pub skipped: u64,
    pub late: u64,
    pub resets: u64,
}

impl Snapshot {
    /// Rough mouth-to-ear estimate excluding converter hardware (~1-3 ms).
    pub fn latency_ms(&self) -> f32 {
        self.remote_period_ms + self.avg_fill_ms + self.queue_ms
    }

    pub fn line(&self) -> String {
        format!(
            "latency ~{:5.1} ms | buffer {:4.1} ms (dal {:4.1}, doel {:4.1}) | klok {:+6.1} ppm (totaal {:+6.1}) | underruns {} verlies {} laat {} skips {} resets {}",
            self.latency_ms(),
            self.avg_fill_ms,
            self.trough_ms,
            self.target_ms,
            self.ppm,
            self.effective_ppm,
            self.underruns,
            self.concealed,
            self.late,
            self.skipped,
            self.resets,
        )
    }
}

fn ms(samples: u32) -> f32 {
    samples as f32 * 1000.0 / SAMPLE_RATE as f32
}

pub struct Session {
    stop: Arc<AtomicBool>,
    stats: Arc<Stats>,
    threads: Vec<JoinHandle<()>>,
    pub local_addr: SocketAddr,
    pub capture: StreamInfo,
    pub render: StreamInfo,
}

impl Session {
    pub fn start(cfg: SessionConfig, backend: &dyn AudioBackend) -> Result<Session, String> {
        let socket = UdpSocket::bind(cfg.bind)
            .map_err(|e| format!("kan UDP-poort {} niet openen: {e}", cfg.bind))?;
        let local_addr = socket.local_addr().map_err(|e| e.to_string())?;
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(|e| e.to_string())?;
        // The clone shares the OS socket, so it must stay blocking (making it
        // non-blocking would also turn the receive loop into a busy spin). A
        // UDP send on a LAN returns immediately anyway.
        let tx_socket = socket.try_clone().map_err(|e| e.to_string())?;

        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Stats::default());
        let (mut pkt_tx, mut pkt_rx) = rtrb::RingBuffer::<RxPacket>::new(128);
        let mut threads = Vec::new();
        let peer = cfg.peer;

        // --- Receive thread ------------------------------------------------
        let (s, st) = (stats.clone(), stop.clone());
        threads.push(
            thread::Builder::new()
                .name("net-rx".into())
                .spawn(move || {
                    #[cfg(windows)]
                    let _mmcss = crate::audio::wasapi::MmcssGuard::pro_audio();
                    let mut buf = [0u8; 2048];
                    let mut pkt = RxPacket {
                        seq: 0,
                        remote_period: 0,
                        frame: [0; FRAME_SAMPLES],
                    };
                    while !st.load(Ordering::Relaxed) {
                        let (n, from) = match socket.recv_from(&mut buf) {
                            Ok(r) => r,
                            // Timeout, or Windows reporting an ICMP "port
                            // unreachable" for an earlier send while the peer
                            // is not running yet.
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
                            Err(_) => continue,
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
                .map_err(|e| e.to_string())?,
        );

        // --- Capture: frame + send -----------------------------------------
        let s = stats.clone();
        let mut frame: Frame = [0; FRAME_SAMPLES];
        let mut filled = 0usize;
        let mut seq = 0u64;
        let mut packet = [0u8; AUDIO_PACKET_LEN];
        let capture_cb = Box::new(move |mut mono: &[i16], period: u32| {
            let period = period.min(u16::MAX as u32) as u16;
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
        });
        let started = backend.start_capture(stop.clone(), capture_cb);
        let (capture, h) = match started {
            Ok(r) => r,
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                return Err(e);
            }
        };
        threads.push(h);

        // --- Render: playout -----------------------------------------------
        let s = stats.clone();
        let mut playout = Playout::new();
        let mut avg_fill = 0.0f32;
        let render_cb = Box::new(move |out: &mut [i16], padding: u32, period: u32| {
            let render_period = period as usize;
            playout.set_render_period(render_period);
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
        });
        let (render, h) = match backend.start_render(stop.clone(), render_cb) {
            Ok(r) => r,
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                for t in threads {
                    let _ = t.join();
                }
                return Err(e);
            }
        };
        threads.push(h);

        Ok(Session {
            stop,
            stats,
            threads,
            local_addr,
            capture,
            render,
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        let s = &self.stats;
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Snapshot {
            sent: l(&s.sent),
            send_errors: l(&s.send_errors),
            received: l(&s.received),
            foreign: l(&s.foreign),
            ring_full: l(&s.ring_full),
            remote_period_ms: ms(s.remote_period.load(Ordering::Relaxed)),
            trough_ms: ms(s.trough.load(Ordering::Relaxed)),
            target_ms: ms(s.target.load(Ordering::Relaxed)),
            avg_fill_ms: ms(s.avg_fill.load(Ordering::Relaxed)),
            queue_ms: ms(s.padding.load(Ordering::Relaxed)),
            ppm: s.ppm_x10.load(Ordering::Relaxed) as f32 / 10.0,
            effective_ppm: s.eff_ppm_x10.load(Ordering::Relaxed) as f32 / 10.0,
            underruns: l(&s.underruns),
            concealed: l(&s.concealed),
            skipped: l(&s.skipped),
            late: l(&s.late),
            resets: l(&s.resets),
        }
    }

    /// True while all session threads are running.
    pub fn is_alive(&self) -> bool {
        self.threads.iter().all(|t| !t.is_finished())
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
    }
}
