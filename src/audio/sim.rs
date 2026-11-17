//! Simulated sound card for the test harness. Runs in real time on its own
//! threads like a WASAPI device: delivers/consumes audio in fixed periods,
//! with its own sample clock that can be off by `ppm` (clock drift).
//!
//! * Capture: every period, generates the next `period` samples from a
//!   [`Signal`] and hands them to the session.
//! * Render: models the device queue exactly. The device plays one sample
//!   every 1/rate seconds, forever; if the queue is empty it plays silence
//!   (a device underrun). Everything it "plays" is appended to a
//!   [`Recording`], so the harness can analyse what the listener would hear.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::backend::{AudioBackend, CaptureFn, RenderFn, StreamInfo};

pub const RATE: f64 = 48_000.0;

/// Deterministic test signal, addressed by absolute sample index.
pub trait Signal: Send {
    fn generate(&mut self, start_index: u64, out: &mut [i16]);
}

#[derive(Debug, Clone)]
pub struct SimDevice {
    pub name: String,
    /// Period in frames (480 = 10 ms, 128 = 2.67 ms).
    pub period: u32,
    /// Clock error of this device in ppm (+ = runs fast).
    pub ppm: f64,
    /// WASAPI exclusive event-driven mode (render only): a ping-pong buffer
    /// of one period. Every event must deliver exactly one period, which the
    /// device starts playing one period later; `padding` is reported as 0.
    pub exclusive: bool,
}

impl SimDevice {
    pub fn new(name: &str, period: u32, ppm: f64) -> Self {
        SimDevice {
            name: name.into(),
            period,
            ppm,
            exclusive: false,
        }
    }

    /// The same device opened in exclusive mode ("Lage-latency modus").
    pub fn exclusive(mut self) -> Self {
        self.exclusive = true;
        self
    }
    fn rate(&self) -> f64 {
        RATE * (1.0 + self.ppm * 1e-6)
    }
    fn info(&self) -> StreamInfo {
        StreamInfo {
            name: format!("{} (sim)", self.name),
            format: format!("48000 Hz, 1 ch, sim, {:+.0} ppm", self.ppm),
            period_frames: self.period,
            buffer_frames: if self.exclusive {
                self.period
            } else {
                self.period * 3
            },
            low_latency: self.exclusive || self.period < 480,
            notice: None,
            device_id: self.name.clone(),
        }
    }
}

/// What the simulated render device played.
#[derive(Debug, Default)]
pub struct Recording {
    /// Moment sample 0 was (or would have been) played.
    pub start: Option<Instant>,
    /// Actual sample rate of the device (includes its ppm error).
    pub rate: f64,
    pub samples: Vec<i16>,
    /// Times the device ran dry after having started playing.
    pub device_underruns: u64,
    /// Worst wake-up lateness of the render thread (scheduler noise), ms.
    pub max_late_ms: f64,
}

pub struct SimBackend {
    pub capture: SimDevice,
    pub render: SimDevice,
    signal: Arc<Mutex<Box<dyn Signal>>>,
    /// Moment capture sample 0 was taken, and the capture clock rate.
    pub capture_start: Arc<Mutex<Option<(Instant, f64)>>>,
    /// Worst wake-up lateness of the capture thread, ms.
    pub capture_max_late_ms: Arc<Mutex<f64>>,
    pub recording: Arc<Mutex<Recording>>,
    /// Sample index (on the capture clock, see `capture_start`) of the first
    /// sample delivered by the current capture stream: sample `k` of what
    /// the session received was taken at index `capture_first + k`.
    pub capture_first: Arc<Mutex<Option<u64>>>,
}

impl SimBackend {
    pub fn new(capture: SimDevice, render: SimDevice, signal: Box<dyn Signal>) -> Self {
        SimBackend {
            capture,
            render,
            signal: Arc::new(Mutex::new(signal)),
            capture_start: Arc::new(Mutex::new(None)),
            capture_max_late_ms: Arc::new(Mutex::new(0.0)),
            recording: Arc::new(Mutex::new(Recording::default())),
            capture_first: Arc::new(Mutex::new(None)),
        }
    }

    /// Replaces what the microphone hears (e.g. a signal that reads this
    /// backend's own `recording`: an acoustic loop from headset to mic).
    pub fn set_signal(&self, signal: Box<dyn Signal>) {
        *self.signal.lock().unwrap() = signal;
    }
}

/// Sleeps until `deadline`; returns how late we actually woke up, in ms.
fn sleep_until(deadline: Instant) -> f64 {
    let now = Instant::now();
    if deadline > now {
        thread::sleep(deadline - now);
    }
    Instant::now()
        .saturating_duration_since(deadline)
        .as_secs_f64()
        * 1000.0
}

fn at(t0: Instant, samples: u64, rate: f64) -> Instant {
    t0 + Duration::from_secs_f64(samples as f64 / rate)
}

impl AudioBackend for SimBackend {
    fn start_capture(
        &self,
        stop: Arc<AtomicBool>,
        mut on_audio: CaptureFn,
    ) -> Result<(StreamInfo, JoinHandle<()>), String> {
        // Restartable like a real device: the device clock (t0) keeps
        // running, so after a restart we continue at "now" and the samples
        // of the closed period are simply never captured.
        let signal = self.signal.clone();
        let dev = self.capture.clone();
        let start_slot = self.capture_start.clone();
        let late_slot = self.capture_max_late_ms.clone();
        let first_slot = self.capture_first.clone();
        let handle = thread::Builder::new()
            .name("sim-capture".into())
            .spawn(move || {
                let rate = dev.rate();
                let period = dev.period as u64;
                let mut buf = vec![0i16; dev.period as usize];
                let t0 = start_slot
                    .lock()
                    .unwrap()
                    .get_or_insert((Instant::now(), rate))
                    .0;
                let mut n = (t0.elapsed().as_secs_f64() * rate / period as f64).ceil() as u64;
                *first_slot.lock().unwrap() = Some(n * period);
                let mut max_late = 0.0f64;
                while !stop.load(Ordering::Relaxed) {
                    // Period n is complete once its last sample has been taken.
                    max_late = max_late.max(sleep_until(at(t0, (n + 1) * period, rate)));
                    if n.is_multiple_of(100) {
                        *late_slot.lock().unwrap() = max_late;
                    }
                    signal.lock().unwrap().generate(n * period, &mut buf);
                    on_audio(&buf, dev.period);
                    n += 1;
                }
            })
            .map_err(|e| e.to_string())?;
        Ok((self.capture.info(), handle))
    }

    fn start_render(
        &self,
        stop: Arc<AtomicBool>,
        mut fill: RenderFn,
    ) -> Result<(StreamInfo, JoinHandle<()>), String> {
        let dev = self.render.clone();
        let rec = self.recording.clone();
        let info = self.render.info();
        let buffer = info.buffer_frames as u64;
        let handle = thread::Builder::new()
            .name("sim-render".into())
            .spawn(move || {
                let rate = dev.rate();
                let period = dev.period as u64;
                let mut out = vec![0i16; buffer as usize];
                let (t0, mut written) = {
                    let mut r = rec.lock().unwrap();
                    let t0 = *r.start.get_or_insert_with(Instant::now);
                    r.rate = rate;
                    r.samples.reserve(rate as usize * 60);
                    (t0, r.samples.len() as u64) // samples handed to the device so far
                };
                // After a restart, resume on the device clock; the gap plays silence.
                let mut n = (t0.elapsed().as_secs_f64() * rate / period as f64).ceil() as u64;
                let mut restarted = written > 0;
                while !stop.load(Ordering::Relaxed) {
                    let played = n * period; // the device clock never stops
                    let mut r = rec.lock().unwrap();
                    if written < played {
                        // Device ran dry: it played silence for the gap.
                        if written > 0 && !restarted {
                            r.device_underruns += 1;
                        }
                        r.samples.resize(played as usize, 0);
                        written = played;
                    }
                    restarted = false;
                    if dev.exclusive {
                        // Ping-pong: the half playing now was filled at the
                        // previous event (or is the silent pre-roll); this
                        // event fills the other half, played one period later.
                        if written < played + period {
                            r.samples.resize((played + period) as usize, 0);
                            written = played + period;
                        }
                        let p = period as usize;
                        let k = fill(&mut out[..p], 0, dev.period).min(p);
                        out[k..p].fill(0);
                        r.samples.extend_from_slice(&out[..p]);
                        written += period;
                    } else {
                        let padding = written - played;
                        let room = (buffer - padding) as usize;
                        let k = fill(&mut out[..room], padding as u32, dev.period).min(room);
                        r.samples.extend_from_slice(&out[..k]);
                        written += k as u64;
                    }
                    drop(r);
                    n += 1;
                    let late = sleep_until(at(t0, n * period, rate));
                    if late > 0.0 {
                        let mut r = rec.lock().unwrap();
                        r.max_late_ms = r.max_late_ms.max(late);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok((info, handle))
    }
}
