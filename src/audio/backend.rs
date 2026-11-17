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

/// One audio endpoint, for the "Microfoon / Uitvoer" choice in the settings
/// window. Portable so UI code can use it on any OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceEntry {
    /// Stable endpoint id (`IMMDevice::GetId`); store this in the config.
    pub id: String,
    /// Friendly name, e.g. "Headset (USB Audio)".
    pub name: String,
    /// The current Windows default device (role eConsole).
    pub is_default: bool,
}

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
    /// Dutch, user-facing tray notice when the stream was opened differently
    /// than configured (exclusive → shared fallback, chosen device missing →
    /// Windows default). `None` when everything went as asked.
    pub notice: Option<String>,
    /// Id of the device actually opened (compare with device notifications).
    pub device_id: String,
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
            if self.low_latency && self.period_frames == self.buffer_frames {
                "exclusive"
            } else if self.low_latency {
                "gedeeld (kleinste periode)"
            } else {
                "gedeeld"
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

/// The real thing: WASAPI devices, either the Windows default (`None`) or a
/// device chosen in the settings window (by [`DeviceEntry::id`]).
///
/// A stream thread ends when WASAPI reports an error; the reason is kept in
/// [`WasapiBackend::last_error`] and, when the device was unplugged or
/// reconfigured, [`WasapiBackend::device_invalidated`] is set. The engine
/// polls these and reopens the streams (at most 1x/s, spec "Apparaten
/// wisselen"). Clones share the error state.
#[cfg(windows)]
#[derive(Debug, Clone, Default)]
pub struct WasapiBackend {
    /// `None` = Windows default capture device (eConsole).
    pub capture_device: Option<String>,
    /// `None` = Windows default render device (eConsole).
    pub render_device: Option<String>,
    /// "Lage-latency modus": try exclusive mode, fall back to shared mode
    /// with a notice in [`StreamInfo::notice`].
    pub low_latency: bool,
    /// Experiment toggles that affect how devices are opened (night run).
    pub experiments: crate::experiments::Experiments,
    /// Error that ended the last stream thread (Dutch-prefixed, for logs).
    pub last_error: Arc<std::sync::Mutex<Option<String>>>,
    /// Set when a stream ended with `AUDCLNT_E_DEVICE_INVALIDATED` /
    /// `AUDCLNT_E_RESOURCES_INVALIDATED`.
    pub device_invalidated: Arc<AtomicBool>,
}

#[cfg(windows)]
impl WasapiBackend {
    /// Active (capture, render) devices; empty lists on error. Runs on a
    /// short-lived helper thread so the caller's COM apartment (e.g. an STA
    /// UI thread) does not matter.
    pub fn list_devices() -> (Vec<DeviceEntry>, Vec<DeviceEntry>) {
        use super::wasapi::{list_devices, ComGuard, Direction};
        std::thread::Builder::new()
            .name("list-devices".into())
            .spawn(|| {
                let Ok(_com) = ComGuard::new() else {
                    return (Vec::new(), Vec::new());
                };
                (
                    list_devices(Direction::Capture).unwrap_or_default(),
                    list_devices(Direction::Render).unwrap_or_default(),
                )
            })
            .ok()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
    }

    /// The error that ended the most recent stream thread, if any.
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// True when a stream ended because its device disappeared/changed.
    pub fn is_device_invalidated(&self) -> bool {
        self.device_invalidated
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Resets [`Self::last_error`] and [`Self::device_invalidated`], e.g.
    /// right before reopening the streams.
    pub fn clear_error(&self) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.device_invalidated
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records a stream-ending error (called on the audio thread after its
    /// realtime loop has exited, so locking is fine).
    fn record(&self, dir: super::wasapi::Direction, e: &windows::core::Error) {
        if super::wasapi::is_device_invalidated(e) {
            self.device_invalidated
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{dir:?}: {e}"));
    }

    fn info(ep: &super::wasapi::Endpoint, notice: Option<String>) -> StreamInfo {
        let i = &ep.info;
        StreamInfo {
            name: i.name.clone(),
            format: if i.detail.is_empty() {
                format!(
                    "{} Hz, {} ch, {:?}",
                    i.format.sample_rate, i.format.channels, i.format.sample
                )
            } else {
                format!(
                    "{} Hz, {} ch, {:?} ({})",
                    i.format.sample_rate, i.format.channels, i.format.sample, i.detail
                )
            },
            // At 48 kHz (identical unless an N3 experiment opened the
            // device at another rate and resamples).
            period_frames: i.internal_frames(i.period_frames),
            buffer_frames: i.internal_frames(i.buffer_frames),
            low_latency: i.low_latency,
            notice,
            device_id: ep.device_id.clone(),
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
        use super::wasapi::{spawn_audio_thread_opts, Direction, NovaOptions};
        let (tx, rx) = std::sync::mpsc::channel();
        let errors = self.clone();
        let handle = spawn_audio_thread_opts(
            Direction::Capture,
            self.capture_device.clone(),
            self.low_latency,
            NovaOptions::from_experiments(&self.experiments),
            tx,
            Self::info,
            move |ep| {
                let period = ep.info.internal_frames(ep.info.period_frames);
                let r = ep.run_capture(&stop, |mono| on_audio(mono, period));
                if let Err(e) = &r {
                    errors.record(Direction::Capture, e);
                }
                r
            },
        );
        let info = rx
            .recv()
            .map_err(|_| "capture-thread gestopt".to_string())??;
        Ok((info, handle))
    }

    fn start_render(
        &self,
        stop: Arc<AtomicBool>,
        mut fill: RenderFn,
    ) -> Result<(StreamInfo, JoinHandle<()>), String> {
        use super::wasapi::{spawn_audio_thread_opts, Direction, NovaOptions};
        let (tx, rx) = std::sync::mpsc::channel();
        let errors = self.clone();
        let handle = spawn_audio_thread_opts(
            Direction::Render,
            self.render_device.clone(),
            self.low_latency,
            NovaOptions::from_experiments(&self.experiments),
            tx,
            Self::info,
            move |ep| {
                let period = ep.info.internal_frames(ep.info.period_frames);
                let r = ep.run_render(&stop, |out, padding| fill(out, padding, period));
                if let Err(e) = &r {
                    errors.record(Direction::Render, e);
                }
                r
            },
        );
        let info = rx
            .recv()
            .map_err(|_| "render-thread gestopt".to_string())??;
        Ok((info, handle))
    }
}
