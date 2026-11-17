//! Audio backend abstraction: the session talks to "a capture stream" and
//! "a render stream" without knowing whether they are real WASAPI devices or
//! simulated ones (see `sim.rs`, used by the test harness).

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread::JoinHandle;

/// Called on the capture thread with mono i16 audio and the device period
/// (in samples). Must be realtime-safe: no allocation, no blocking.
pub type CaptureFn = Box<dyn FnMut(&[i16], u32) + Send>;

/// Called on the render thread once per device event with room for
/// `out.len()` samples, the frames still queued in the device (`padding`) and
/// the device period. Returns how many samples of `out` it filled.
pub type RenderFn = Box<dyn FnMut(&mut [i16], u32, u32) -> usize + Send>;

/// Plain description of an opened stream, for logging and statistics.
#[derive(Debug, Clone)]
pub struct StreamInfo {
    pub name: String,
    /// Native device format, e.g. "48000 Hz, 2 ch, F32".
    pub format: String,
    /// Device period in frames at 48 kHz.
    pub period_frames: u32,
    pub buffer_frames: u32,
    /// Low-latency path (IAudioClient3 or exclusive) in use.
    pub low_latency: bool,
}

impl StreamInfo {
    pub fn period_ms(&self) -> f32 {
        self.period_frames as f32 / 48.0
    }

    pub fn describe(&self, label: &str) -> String {
        format!(
            "{label}: {}\n    {}, periode {:.2} ms ({} frames), buffer {} frames, {}",
            self.name,
            self.format,
            self.period_ms(),
            self.period_frames,
            self.buffer_frames,
            if self.low_latency {
                "low-latency"
            } else {
                "standaard"
            },
        )
    }
}

/// A source of capture and render streams. Each `start_*` opens the device,
/// spawns its realtime thread and returns once the device is running (or
/// failed to open). The thread runs until `stop` is set.
pub trait AudioBackend: Send + Sync {
    fn start_capture(
        &self,
        stop: Arc<AtomicBool>,
        on_audio: CaptureFn,
    ) -> Result<(StreamInfo, JoinHandle<()>), String>;

    fn start_render(
        &self,
        stop: Arc<AtomicBool>,
        fill: RenderFn,
    ) -> Result<(StreamInfo, JoinHandle<()>), String>;
}

/// The real thing: Windows default devices via WASAPI.
#[cfg(windows)]
pub struct WasapiBackend;

#[cfg(windows)]
impl WasapiBackend {
    fn info(i: &super::wasapi::EndpointInfo) -> StreamInfo {
        StreamInfo {
            name: i.name.clone(),
            format: format!(
                "{} Hz, {} ch, {:?}",
                i.format.sample_rate, i.format.channels, i.format.sample
            ),
            period_frames: i.period_frames,
            buffer_frames: i.buffer_frames,
            low_latency: i.low_latency,
        }
    }
}

#[cfg(windows)]
impl AudioBackend for WasapiBackend {
    fn start_capture(
        &self,
        stop: Arc<AtomicBool>,
        mut on_audio: CaptureFn,
    ) -> Result<(StreamInfo, JoinHandle<()>), String> {
        use super::wasapi::{spawn_audio_thread, Direction};
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = spawn_audio_thread(Direction::Capture, tx, move |ep| {
            let period = ep.info.period_frames;
            ep.run_capture(&stop, |mono| on_audio(mono, period))
        });
        let info = rx
            .recv()
            .map_err(|_| "capture-thread gestopt".to_string())??;
        Ok((Self::info(&info), handle))
    }

    fn start_render(
        &self,
        stop: Arc<AtomicBool>,
        mut fill: RenderFn,
    ) -> Result<(StreamInfo, JoinHandle<()>), String> {
        use super::wasapi::{spawn_audio_thread, Direction};
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = spawn_audio_thread(Direction::Render, tx, move |ep| {
            let period = ep.info.period_frames;
            ep.run_render(&stop, |out, padding| fill(out, padding, period))
        });
        let info = rx
            .recv()
            .map_err(|_| "render-thread gestopt".to_string())??;
        Ok((Self::info(&info), handle))
    }
}
