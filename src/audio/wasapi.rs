//! Thin WASAPI wrapper: open the default endpoint, run an event-driven
//! capture or render loop on the calling thread.
//!
//! Strategy (spec: "Audio-pipeline"):
//! * Mix format is 48 kHz → `IAudioClient3::InitializeSharedAudioStream` with
//!   the smallest period the driver allows (often 10 ms, sometimes ~2.7 ms).
//! * Otherwise → classic `Initialize` with AUTOCONVERTPCM so Windows resamples
//!   to 48 kHz for us (default period, usually 10 ms).
//! * Stream category GameChat so Windows does not duck game audio (D13).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

use windows::core::{w, Result, GUID};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForSingleObject,
};

use super::convert::{DeviceFormat, SampleFormat};

pub const INTERNAL_RATE: u32 = 48_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Capture,
    Render,
}

/// Plain-data description of an opened endpoint (Send, for reporting).
#[derive(Debug, Clone)]
pub struct EndpointInfo {
    pub name: String,
    pub format: DeviceFormat,
    /// Device period in frames: the size of the chunks we get/give per event.
    pub period_frames: u32,
    /// Total WASAPI buffer size in frames.
    pub buffer_frames: u32,
    /// True when the IAudioClient3 low-latency path is used.
    pub low_latency: bool,
}

impl EndpointInfo {
    pub fn period_ms(&self) -> f32 {
        self.period_frames as f32 * 1000.0 / self.format.sample_rate as f32
    }
}

/// Initialises COM (MTA) for the current thread; uninitialises on drop.
pub struct ComGuard;

impl ComGuard {
    pub fn new() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(ComGuard)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Registers the current thread with MMCSS "Pro Audio"; reverts on drop.
pub struct MmcssGuard(HANDLE);

impl MmcssGuard {
    pub fn pro_audio() -> Result<Self> {
        let mut task_index = 0u32;
        let h = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index)? };
        Ok(MmcssGuard(h))
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

struct EventHandle(HANDLE);

impl Drop for EventHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub struct Endpoint {
    client: IAudioClient,
    event: EventHandle,
    pub info: EndpointInfo,
}

fn friendly_name(device: &IMMDevice) -> Result<String> {
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ)?;
        let value = store.GetValue(&PKEY_Device_FriendlyName)?;
        Ok(value.to_string())
    }
}

/// Interprets a WAVEFORMATEX(TENSIBLE) pointer returned by WASAPI.
unsafe fn parse_format(ptr: *const WAVEFORMATEX) -> Option<DeviceFormat> {
    let wf = std::ptr::read_unaligned(ptr);
    let tag = wf.wFormatTag as u32;
    let bits = wf.wBitsPerSample;
    let is_float = if tag == WAVE_FORMAT_EXTENSIBLE {
        let ext = std::ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE);
        let sub: GUID = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            true
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            false
        } else {
            return None;
        }
    } else if tag == WAVE_FORMAT_IEEE_FLOAT {
        true
    } else if tag == WAVE_FORMAT_PCM {
        false
    } else {
        return None;
    };
    let sample = match (is_float, bits) {
        (true, 32) => SampleFormat::F32,
        (false, 16) => SampleFormat::I16,
        (false, 32) => SampleFormat::I32,
        _ => return None,
    };
    Some(DeviceFormat {
        sample_rate: wf.nSamplesPerSec,
        channels: wf.nChannels,
        sample,
    })
}

fn float_format(rate: u32, channels: u16) -> WAVEFORMATEXTENSIBLE {
    let block = channels * 4;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block as u32,
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                - std::mem::size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: 0,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

fn unsupported(what: &str) -> windows::core::Error {
    windows::core::Error::new(AUDCLNT_E_UNSUPPORTED_FORMAT, what)
}

impl Endpoint {
    /// Opens the Windows default device (role eConsole) for `dir`.
    /// Must be called on a thread that holds a [`ComGuard`].
    pub fn open_default(dir: Direction) -> Result<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let flow = match dir {
                Direction::Capture => eCapture,
                Direction::Render => eRender,
            };
            let device = enumerator.GetDefaultAudioEndpoint(flow, eConsole)?;
            let name = friendly_name(&device).unwrap_or_else(|_| "<onbekend>".into());

            let client3: IAudioClient3 = device.Activate(CLSCTX_ALL, None)?;
            let props = AudioClientProperties {
                cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                bIsOffload: false.into(),
                eCategory: AudioCategory_GameChat,
                Options: AUDCLNT_STREAMOPTIONS_NONE,
            };
            client3.SetClientProperties(&props)?;

            let mix = client3.GetMixFormat()?;
            let mix_fmt = parse_format(mix);
            let result = Self::init(&client3, mix, mix_fmt);
            CoTaskMemFree(Some(mix as *const _));
            let (format, period_frames, low_latency) = result?;

            let event = EventHandle(CreateEventW(None, false, false, None)?);
            client3.SetEventHandle(event.0)?;
            let buffer_frames = client3.GetBufferSize()?;

            Ok(Endpoint {
                client: client3.into(),
                event,
                info: EndpointInfo {
                    name,
                    format,
                    period_frames,
                    buffer_frames,
                    low_latency,
                },
            })
        }
    }

    unsafe fn init(
        client: &IAudioClient3,
        mix: *const WAVEFORMATEX,
        mix_fmt: Option<DeviceFormat>,
    ) -> Result<(DeviceFormat, u32, bool)> {
        // Preferred: low-latency shared stream in the native mix format.
        if let Some(fmt) = mix_fmt.filter(|f| f.sample_rate == INTERNAL_RATE) {
            let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            client.GetSharedModeEnginePeriod(mix, &mut def, &mut fund, &mut min, &mut max)?;
            if client
                .InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, min, mix, None)
                .is_ok()
            {
                return Ok((fmt, min, true));
            }
        }

        // Fallback: let Windows convert to 48 kHz float for us.
        let channels = std::ptr::read_unaligned(mix).nChannels.max(1);
        let want = float_format(INTERNAL_RATE, channels);
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            0,
            0,
            &want.Format,
            None,
        )?;
        let fmt = parse_format(&want.Format).ok_or_else(|| unsupported("float format"))?;
        let mut period_hns = 0i64;
        client.GetDevicePeriod(Some(&mut period_hns), None)?;
        let period_frames = (period_hns as u64 * INTERNAL_RATE as u64 / 10_000_000) as u32;
        Ok((fmt, period_frames, false))
    }

    fn wait(&self) -> bool {
        unsafe { WaitForSingleObject(self.event.0, 200) == WAIT_OBJECT_0 }
    }

    /// Event-driven capture loop. `on_audio` receives mono i16 chunks.
    /// Runs until `stop` is set or a WASAPI error occurs.
    pub fn run_capture(&self, stop: &AtomicBool, mut on_audio: impl FnMut(&[i16])) -> Result<()> {
        let capture: IAudioCaptureClient = unsafe { self.client.GetService()? };
        let fmt = self.info.format;
        let block = fmt.block_align();
        // Allocated once, before the realtime loop.
        let mut mono = vec![0i16; self.info.buffer_frames as usize];

        unsafe { self.client.Start()? };
        while !stop.load(Ordering::Relaxed) {
            if !self.wait() {
                continue;
            }
            loop {
                let next = unsafe { capture.GetNextPacketSize()? };
                if next == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)? };
                let n = (frames as usize).min(mono.len());
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    mono[..n].fill(0);
                } else {
                    let bytes = unsafe { std::slice::from_raw_parts(data, n * block) };
                    super::convert::device_to_mono(bytes, &fmt, &mut mono[..n]);
                }
                unsafe { capture.ReleaseBuffer(frames)? };
                on_audio(&mono[..n]);
            }
        }
        unsafe { self.client.Stop()? };
        Ok(())
    }

    /// Event-driven render loop. On every device event `fill(out, padding)` is
    /// called with room for `out.len()` frames and the number of frames still
    /// queued in the device (`padding`). It returns how many frames of `out` it
    /// filled; only those are submitted. Returning fewer than the room is
    /// normal: it keeps latency low instead of padding the device with silence.
    pub fn run_render(
        &self,
        stop: &AtomicBool,
        mut fill: impl FnMut(&mut [i16], u32) -> usize,
    ) -> Result<()> {
        let render: IAudioRenderClient = unsafe { self.client.GetService()? };
        let fmt = self.info.format;
        let block = fmt.block_align();
        let total = self.info.buffer_frames;
        let mut mono = vec![0i16; total as usize];

        // Pre-roll one period of silence so the first event has something to play.
        unsafe {
            let pre = self.info.period_frames.min(total);
            render.GetBuffer(pre)?;
            render.ReleaseBuffer(pre, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            self.client.Start()?;
        }
        while !stop.load(Ordering::Relaxed) {
            if !self.wait() {
                continue;
            }
            let padding = unsafe { self.client.GetCurrentPadding()? };
            let room = (total - padding) as usize;
            let n = fill(&mut mono[..room], padding).min(room);
            if n == 0 {
                continue;
            }
            unsafe {
                let data = render.GetBuffer(n as u32)?;
                let bytes = std::slice::from_raw_parts_mut(data, n * block);
                super::convert::mono_to_device(&mono[..n], &fmt, bytes);
                render.ReleaseBuffer(n as u32, 0)?;
            }
        }
        unsafe { self.client.Stop()? };
        Ok(())
    }
}

pub fn describe(label: &str, i: &EndpointInfo) {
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

/// Spawns a thread that initialises COM + MMCSS, opens the default device for
/// `dir`, sends its [`EndpointInfo`] (or the error) over `info_tx`, then runs
/// `body` until it returns.
pub fn spawn_audio_thread<F>(
    dir: Direction,
    info_tx: mpsc::Sender<std::result::Result<EndpointInfo, String>>,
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
