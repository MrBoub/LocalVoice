//! Thin WASAPI wrapper: open the default endpoint, run an event-driven
//! capture or render loop on the calling thread.
//!
//! Strategy (spec: "Audio-pipeline"):
//! * Mix format is 48 kHz → `IAudioClient3::InitializeSharedAudioStream` with
//!   the smallest period the driver allows (often 10 ms, sometimes ~2.7 ms).
//! * Otherwise → classic `Initialize` with AUTOCONVERTPCM so Windows resamples
//!   to 48 kHz for us (default period, usually 10 ms).
//! * Stream category GameChat so Windows does not duck game audio (D13).
//! * Exclusive mode ("Lage-latency modus", D4) via [`Endpoint::open`] /
//!   [`Endpoint::open_default_with`] with [`ShareMode::Exclusive`]; see
//!   `Endpoint::open_exclusive`. [`open_with_fallback`] adds the automatic
//!   shared-mode fallback plus the tray notice.
//! * A user-chosen device ("Instellingenvenster": Microfoon / Uitvoer) is
//!   opened by id ([`Endpoint::open`]); when it is gone we fall back to the
//!   Windows default (spec: "Apparaten wisselen"). [`list_devices`] fills the
//!   settings dropdowns.
//!
//! Errors keep their WASAPI HRESULT. Use [`is_device_invalidated`] to detect
//! an unplugged/changed device (reopen the stream) and
//! [`exclusive_unavailable`] to decide on the shared-mode fallback.
//!
//! Night run N3 (Arctis Nova 5): [`open_with_options`] takes
//! [`NovaOptions`] (experiment toggles, all off = the behaviour above,
//! unchanged). The variants themselves live in `nova_win.rs`; this file only
//! carries the hooks: device-side resampling for exclusive streams at other
//! rates, timer-driven (polling) exclusive streams, RAW / per-format shared
//! streams and the shared-mode late write.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

use std::sync::atomic::AtomicU64;
use windows::core::{w, Interface, Result, GUID, HSTRING};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, E_INVALIDARG, HANDLE, S_OK, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::{VT_BLOB, VT_BOOL, VT_EMPTY, VT_LPWSTR};

pub use super::backend::DeviceEntry;
use super::convert::{DeviceFormat, SampleFormat};
use super::exclusive::{aligned_period_hns, channel_mask, FormatCandidate, EXCLUSIVE_CANDIDATES};
pub use super::exclusive::{ExclusiveUnavailable, ShareMode};
pub use super::nova::NovaOptions;
use super::resample::Resampler;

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
    /// Diagnostics for the log: the periods the shared-mode engine offers,
    /// or why exclusive/low-latency was not possible. May be empty.
    pub detail: String,
}

impl EndpointInfo {
    pub fn period_ms(&self) -> f32 {
        self.period_frames as f32 * 1000.0 / self.format.sample_rate as f32
    }

    /// `frames` at the device rate expressed at [`INTERNAL_RATE`]. Identity
    /// for 48 kHz devices (every stream unless an N3 experiment opened the
    /// device at another rate).
    pub fn internal_frames(&self, frames: u32) -> u32 {
        super::nova::convert_frames(frames, self.format.sample_rate, INTERNAL_RATE)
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

pub(super) struct EventHandle(pub(super) HANDLE);

impl Drop for EventHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub struct Endpoint {
    pub(super) client: IAudioClient,
    /// Event set by WASAPI, or (for [`Endpoint::polling`]) a waitable timer
    /// that [`Endpoint::wait`] arms itself.
    pub(super) event: EventHandle,
    pub info: EndpointInfo,
    /// Share mode this endpoint was opened in. In exclusive mode
    /// `info.low_latency` is also true and `info.period_frames ==
    /// info.buffer_frames` (one event = one full buffer).
    pub mode: ShareMode,
    /// `IMMDevice::GetId` of the opened device, to compare with the device
    /// ids in `platform::device_notify::DeviceEvent`.
    pub device_id: String,
    /// True when a specific device id was requested but that device no
    /// longer exists (or is not active), so the Windows default was opened.
    pub fell_back_to_default: bool,
    /// N3 `nova_excl_polling`: exclusive stream without event callback; the
    /// loops poll the padding on a high-resolution timer every `poll_hns`.
    pub(super) polling: bool,
    pub(super) poll_hns: i64,
    /// N3 `nova_shared_late_write`: shared-mode render waits this long
    /// (100 ns) after the engine's event before writing. 0 = off.
    pub(super) late_write_hns: i64,
    /// Timer for the late write (created only when `late_write_hns > 0`).
    pub(super) late_timer: Option<EventHandle>,
    /// Late writes that missed the engine pass (logged when the loop ends).
    pub(super) late_misses: AtomicU64,
}

/// True when `e` means the endpoint is gone or was reconfigured
/// (`AUDCLNT_E_DEVICE_INVALIDATED`, e.g. headset unplugged, or
/// `AUDCLNT_E_RESOURCES_INVALIDATED`). The stream is dead: drop the
/// [`Endpoint`] and open the (new) default device again (spec: at most 1x/s).
/// See <https://learn.microsoft.com/windows/win32/coreaudio/recovering-from-an-invalid-device-error>.
pub fn is_device_invalidated(e: &windows::core::Error) -> bool {
    let c = e.code();
    c == AUDCLNT_E_DEVICE_INVALIDATED || c == AUDCLNT_E_RESOURCES_INVALIDATED
}

/// Classifies an error from `open_default_with(_, ShareMode::Exclusive)`:
/// `Some(reason)` means "fall back to shared mode and show `reason.notice()`";
/// `None` means some other failure (e.g. no device at all), which shared mode
/// will most likely hit too.
pub fn exclusive_unavailable(e: &windows::core::Error) -> Option<ExclusiveUnavailable> {
    let c = e.code();
    if c == AUDCLNT_E_DEVICE_IN_USE {
        Some(ExclusiveUnavailable::DeviceInUse)
    } else if c == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
        Some(ExclusiveUnavailable::NotAllowed)
    } else if c == AUDCLNT_E_UNSUPPORTED_FORMAT
        || c == AUDCLNT_E_BUFFER_SIZE_ERROR
        || c == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED
        || c == AUDCLNT_E_INVALID_DEVICE_PERIOD
        || c == AUDCLNT_E_ENDPOINT_CREATE_FAILED
        || c == E_INVALIDARG
    {
        Some(ExclusiveUnavailable::UnsupportedFormat)
    } else {
        None
    }
}

pub(super) fn device_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let p = device.GetId()?;
        let id = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(id)
    }
}

/// WAVEFORMATEXTENSIBLE for an exclusive-mode candidate at `rate`.
pub(super) fn candidate_format(c: FormatCandidate, rate: u32) -> WAVEFORMATEXTENSIBLE {
    let block = c.channels * c.container_bits() / 8;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: c.channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block as u32,
            nBlockAlign: block,
            wBitsPerSample: c.container_bits(),
            cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                - std::mem::size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: c.valid_bits,
        },
        dwChannelMask: channel_mask(c.channels),
        SubFormat: if c.is_float() {
            KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else {
            KSDATAFORMAT_SUBTYPE_PCM
        },
    }
}

/// Activates a fresh IAudioClient on `device` and (best effort) tags it as
/// GameChat. `SetClientProperties` must precede `Initialize`.
pub(super) unsafe fn activate_exclusive_client(device: &IMMDevice) -> Result<IAudioClient> {
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    if let Ok(c2) = client.cast::<IAudioClient2>() {
        let props = AudioClientProperties {
            cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
            bIsOffload: false.into(),
            eCategory: AudioCategory_GameChat,
            Options: AUDCLNT_STREAMOPTIONS_NONE,
        };
        let _ = c2.SetClientProperties(&props);
    }
    Ok(client)
}

pub(super) fn flow(dir: Direction) -> EDataFlow {
    match dir {
        Direction::Capture => eCapture,
        Direction::Render => eRender,
    }
}

pub(super) fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// Active endpoints for `dir`, with the Windows default (role eConsole)
/// flagged. Must be called on a thread that holds a [`ComGuard`].
pub fn list_devices(dir: Direction) -> Result<Vec<DeviceEntry>> {
    unsafe {
        let enumerator = enumerator()?;
        let default_id = enumerator
            .GetDefaultAudioEndpoint(flow(dir), eConsole)
            .ok()
            .and_then(|d| device_id(&d).ok());
        let collection = enumerator.EnumAudioEndpoints(flow(dir), DEVICE_STATE_ACTIVE)?;
        let count = collection.GetCount()?;
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(device) = collection.Item(i) else {
                continue;
            };
            let Ok(id) = device_id(&device) else {
                continue;
            };
            let name = friendly_name(&device).unwrap_or_else(|_| "<onbekend>".into());
            let is_default = default_id.as_deref() == Some(id.as_str());
            out.push(DeviceEntry {
                id,
                name,
                is_default,
            });
        }
        Ok(out)
    }
}

/// Resolves `device_id` to an active device, or the default (eConsole) one.
/// The bool is true when `device_id` was given but could not be used.
pub(super) fn resolve_device(dir: Direction, device_id: Option<&str>) -> Result<(IMMDevice, bool)> {
    unsafe {
        let enumerator = enumerator()?;
        if let Some(id) = device_id {
            if let Ok(device) = enumerator.GetDevice(&HSTRING::from(id)) {
                // GetDevice also returns unplugged/disabled endpoints.
                if device.GetState().is_ok_and(|s| s == DEVICE_STATE_ACTIVE) {
                    return Ok((device, false));
                }
            }
        }
        let device = enumerator.GetDefaultAudioEndpoint(flow(dir), eConsole)?;
        Ok((device, device_id.is_some()))
    }
}

/// Text of a device property. Strings and booleans are read directly:
/// `to_string` goes through PropVariantToBSTR, which Wine lacks (calling it
/// there ends the process, and the test lab runs on Wine).
pub(super) unsafe fn prop_text(value: &PROPVARIANT) -> String {
    let raw = &value.Anonymous.Anonymous;
    if raw.vt == VT_LPWSTR && !raw.Anonymous.pwszVal.is_null() {
        return raw.Anonymous.pwszVal.to_string().unwrap_or_default();
    }
    if raw.vt == VT_BOOL {
        return raw.Anonymous.boolVal.as_bool().to_string();
    }
    if raw.vt == VT_EMPTY {
        return String::new();
    }
    value.to_string()
}

pub(super) fn friendly_name(device: &IMMDevice) -> Result<String> {
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ)?;
        let value = store.GetValue(&PKEY_Device_FriendlyName)?;
        Ok(prop_text(&value))
    }
}

/// Interprets a WAVEFORMATEX(TENSIBLE) pointer returned by WASAPI.
pub(super) unsafe fn parse_format(ptr: *const WAVEFORMATEX) -> Option<DeviceFormat> {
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
        (false, 24) => SampleFormat::I24,
        (false, 32) => SampleFormat::I32,
        _ => return None,
    };
    Some(DeviceFormat {
        sample_rate: wf.nSamplesPerSec,
        channels: wf.nChannels,
        sample,
    })
}

/// The device's native format (`PKEY_AudioEngine_DeviceFormat`: what the
/// Windows audio engine itself sends to / receives from the driver), as an
/// exclusive-mode candidate plus a description for diagnostics. That is the
/// format a driver is most likely to accept in exclusive mode, e.g. packed
/// 24-bit stereo on many USB headsets. `None` if unreadable or unusable.
pub(super) unsafe fn native_format(device: &IMMDevice) -> Option<(DeviceFormat, FormatCandidate)> {
    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let value = store.GetValue(&PKEY_AudioEngine_DeviceFormat).ok()?;
    let raw = &value.Anonymous.Anonymous;
    if raw.vt != VT_BLOB {
        return None;
    }
    let blob = raw.Anonymous.blob;
    let len = blob.cbSize as usize;
    if blob.pBlobData.is_null() || len < std::mem::size_of::<WAVEFORMATEX>() {
        return None;
    }
    let ptr = blob.pBlobData as *const WAVEFORMATEX;
    let wf = std::ptr::read_unaligned(ptr);
    let extensible = wf.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE;
    if extensible && len < std::mem::size_of::<WAVEFORMATEXTENSIBLE>() {
        return None;
    }
    let fmt = parse_format(ptr)?;
    let valid_bits = if extensible {
        let ext = std::ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE);
        match ext.Samples.wValidBitsPerSample {
            0 => wf.wBitsPerSample,
            v => v,
        }
    } else {
        wf.wBitsPerSample
    };
    let candidate = FormatCandidate::new(fmt.channels, fmt.sample, valid_bits);
    Some((fmt, candidate))
}

pub(super) fn float_format(rate: u32, channels: u16) -> WAVEFORMATEXTENSIBLE {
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

/// Tags a shared-mode client as GameChat (D13) with stream `options`.
/// `SetClientProperties` must precede `Initialize`.
pub(super) unsafe fn set_game_chat(
    client: &IAudioClient3,
    options: AUDCLNT_STREAMOPTIONS,
) -> Result<()> {
    let props = AudioClientProperties {
        cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
        bIsOffload: false.into(),
        eCategory: AudioCategory_GameChat,
        Options: options,
    };
    client.SetClientProperties(&props)
}

pub(super) fn unsupported(what: &str) -> windows::core::Error {
    windows::core::Error::new(AUDCLNT_E_UNSUPPORTED_FORMAT, what)
}

impl Endpoint {
    /// Opens the Windows default device (role eConsole) for `dir` in shared
    /// mode. Must be called on a thread that holds a [`ComGuard`].
    pub fn open_default(dir: Direction) -> Result<Self> {
        Self::open_default_with(dir, ShareMode::Shared)
    }

    /// Opens the Windows default device (role eConsole) for `dir` in `mode`.
    /// Must be called on a thread that holds a [`ComGuard`].
    ///
    /// For [`ShareMode::Exclusive`] there is no automatic fallback: on error,
    /// call [`exclusive_unavailable`]; if it returns `Some`, open again with
    /// [`ShareMode::Shared`] and show the notice.
    pub fn open_default_with(dir: Direction, mode: ShareMode) -> Result<Self> {
        Self::open(dir, None, mode)
    }

    /// Opens `device_id` (an `IMMDevice::GetId` string, e.g. from
    /// [`list_devices`]) or, for `None`, the Windows default device (role
    /// eConsole) for `dir` in `mode`. If `device_id` no longer exists or is
    /// not active, the default device is opened instead and
    /// [`Endpoint::fell_back_to_default`] is set. Must be called on a thread
    /// that holds a [`ComGuard`].
    ///
    /// Same exclusive-mode rules as [`Endpoint::open_default_with`].
    pub fn open(dir: Direction, device_id: Option<&str>, mode: ShareMode) -> Result<Self> {
        let (device, fell_back_to_default) = resolve_device(dir, device_id)?;
        let mut ep = Self::open_device(&device, mode, &NovaOptions::default())?;
        ep.fell_back_to_default = fell_back_to_default;
        Ok(ep)
    }

    pub(super) fn open_device(
        device: &IMMDevice,
        mode: ShareMode,
        opts: &NovaOptions,
    ) -> Result<Self> {
        unsafe {
            let name = friendly_name(device).unwrap_or_else(|_| "<onbekend>".into());
            let device_id = device_id(device).unwrap_or_default();
            if mode == ShareMode::Exclusive {
                return Self::open_exclusive(device, name, device_id);
            }

            let (client3, format, period_frames, low_latency, detail) =
                if opts.shared_raw || opts.shared_format_sweep {
                    // N3 experiments: RAW stream option / per-format periods.
                    super::nova_win::open_shared_variant(device, opts)?
                } else {
                    let client3: IAudioClient3 = device.Activate(CLSCTX_ALL, None)?;
                    set_game_chat(&client3, AUDCLNT_STREAMOPTIONS_NONE)?;
                    let mix = client3.GetMixFormat()?;
                    let mix_fmt = parse_format(mix);
                    let result = Self::init(&client3, mix, mix_fmt);
                    CoTaskMemFree(Some(mix as *const _));
                    let (format, period_frames, low_latency, detail) = result?;
                    (client3, format, period_frames, low_latency, detail)
                };

            let event = EventHandle(CreateEventW(None, false, false, None)?);
            client3.SetEventHandle(event.0)?;
            let buffer_frames = client3.GetBufferSize()?;

            let mut ep = Endpoint {
                client: client3.into(),
                event,
                info: EndpointInfo {
                    name,
                    format,
                    period_frames,
                    buffer_frames,
                    low_latency,
                    detail,
                },
                mode: ShareMode::Shared,
                device_id,
                fell_back_to_default: false,
                polling: false,
                poll_hns: 0,
                late_write_hns: 0,
                late_timer: None,
                late_misses: AtomicU64::new(0),
            };
            if opts.shared_late_write {
                super::nova_win::enable_late_write(&mut ep);
            }
            Ok(ep)
        }
    }

    /// Exclusive, event-driven stream at the device's minimum period.
    ///
    /// Follows <https://learn.microsoft.com/windows/win32/coreaudio/exclusive-mode-streams>
    /// and the `Initialize` remarks
    /// (<https://learn.microsoft.com/windows/win32/api/audioclient/nf-audioclient-iaudioclient-initialize>):
    /// 1. pick the first of [`EXCLUSIVE_CANDIDATES`] (48 kHz) for which
    ///    `IsFormatSupported(EXCLUSIVE)` returns `S_OK` (exclusive mode has
    ///    no "closest match");
    /// 2. `Initialize(EXCLUSIVE, EVENTCALLBACK, min, min)` with the minimum
    ///    device period: event-driven exclusive requires buffer duration ==
    ///    periodicity;
    /// 3. on `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`: read the aligned size with
    ///    `GetBufferSize`, release the client, activate a new one and
    ///    initialise it with `aligned_period_hns(frames)`.
    ///
    /// Errors keep their HRESULT (`AUDCLNT_E_DEVICE_IN_USE`,
    /// `AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED`, `AUDCLNT_E_UNSUPPORTED_FORMAT`,
    /// ...); classify them with [`exclusive_unavailable`].
    unsafe fn open_exclusive(device: &IMMDevice, name: String, device_id: String) -> Result<Self> {
        let mut client = activate_exclusive_client(device)?;

        let mut min_hns = 0i64;
        client.GetDevicePeriod(None, Some(&mut min_hns))?;

        // The device's native format first (if 48 kHz), then the fixed list.
        let native = native_format(device);
        let native_48k = native
            .filter(|(f, _)| f.sample_rate == INTERNAL_RATE)
            .map(|(_, c)| c);
        let (candidate, wfx) = native_48k
            .into_iter()
            .chain(EXCLUSIVE_CANDIDATES)
            .map(|c| (c, candidate_format(c, INTERNAL_RATE)))
            .find(|(_, wfx)| {
                client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &wfx.Format, None) == S_OK
            })
            .ok_or_else(|| {
                let dev = native.map_or("onbekend".to_string(), |(f, c)| {
                    format!(
                        "{} Hz, {} ch, {:?} ({} bit)",
                        f.sample_rate, f.channels, f.sample, c.valid_bits
                    )
                });
                unsupported(&format!(
                    "geen 48 kHz exclusive-formaat; apparaatformaat {dev}"
                ))
            })?;

        let init = |client: &IAudioClient, hns: i64| {
            client.Initialize(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                hns,
                hns,
                &wfx.Format,
                None,
            )
        };
        match init(&client, min_hns) {
            Ok(()) => {}
            Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                // GetBufferSize returns the next-highest aligned size even
                // though Initialize failed; the client itself is unusable.
                let frames = client.GetBufferSize()?;
                drop(client);
                client = activate_exclusive_client(device)?;
                init(&client, aligned_period_hns(frames, INTERNAL_RATE))?;
            }
            Err(e) => return Err(e),
        }

        let event = EventHandle(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(event.0)?;
        // Event-driven exclusive: GetBufferSize is the size of one of the two
        // ping-pong buffers, i.e. exactly one period.
        let buffer_frames = client.GetBufferSize()?;

        Ok(Endpoint {
            client,
            event,
            info: EndpointInfo {
                name,
                format: DeviceFormat {
                    sample_rate: INTERNAL_RATE,
                    channels: candidate.channels,
                    sample: candidate.sample,
                },
                period_frames: buffer_frames,
                buffer_frames,
                low_latency: true,
                detail: format!("exclusive, min. apparaatperiode {min_hns} x 100 ns"),
            },
            mode: ShareMode::Exclusive,
            device_id,
            fell_back_to_default: false,
            polling: false,
            poll_hns: 0,
            late_write_hns: 0,
            late_timer: None,
            late_misses: AtomicU64::new(0),
        })
    }

    pub(super) unsafe fn init(
        client: &IAudioClient3,
        mix: *const WAVEFORMATEX,
        mix_fmt: Option<DeviceFormat>,
    ) -> Result<(DeviceFormat, u32, bool, String)> {
        let mut detail = String::new();
        // Preferred: low-latency shared stream in the native mix format.
        if let Some(fmt) = mix_fmt.filter(|f| f.sample_rate == INTERNAL_RATE) {
            let (mut def, mut fund, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            // The engine runs at one period for all its streams: if another
            // app already runs it at a larger one, ours gets that one too.
            let mut cur_fmt = std::ptr::null_mut();
            let mut cur = 0u32;
            let _ = client.GetCurrentSharedModeEnginePeriod(&mut cur_fmt, &mut cur);
            if !cur_fmt.is_null() {
                CoTaskMemFree(Some(cur_fmt as *const _));
            }
            // An error here only rules out the low-latency path; the classic
            // Initialize below may still work.
            match client.GetSharedModeEnginePeriod(mix, &mut def, &mut fund, &mut min, &mut max) {
                Ok(()) => {
                    detail = format!(
                        "engine-periodes (frames): standaard {def}, fundamenteel {fund}, min {min}, max {max}, nu {cur}"
                    );
                    match client.InitializeSharedAudioStream(
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        min,
                        mix,
                        None,
                    ) {
                        Ok(()) => return Ok((fmt, min, true, detail)),
                        Err(e) => detail = format!("{detail}; InitializeSharedAudioStream: {e}"),
                    }
                }
                Err(e) => detail = format!("GetSharedModeEnginePeriod: {e}"),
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
        Ok((fmt, period_frames, false, detail))
    }

    fn wait(&self) -> bool {
        if self.polling {
            // Timer-driven exclusive stream (N3): re-arm the one-shot timer.
            super::nova_win::arm_timer(&self.event, self.poll_hns);
        }
        unsafe { WaitForSingleObject(self.event.0, 200) == WAIT_OBJECT_0 }
    }

    /// Resampler from the device rate to [`INTERNAL_RATE`] (capture) or back
    /// (render); `None` for 48 kHz devices, i.e. always in default behaviour.
    fn resampler(&self, to_device: bool) -> Option<Resampler> {
        let rate = self.info.format.sample_rate;
        (rate != INTERNAL_RATE).then(|| {
            if to_device {
                Resampler::new(INTERNAL_RATE, rate)
            } else {
                Resampler::new(rate, INTERNAL_RATE)
            }
        })
    }

    /// Event-driven capture loop. `on_audio` receives mono i16 chunks.
    /// Runs until `stop` is set or a WASAPI error occurs. When the device
    /// disappears the returned error satisfies [`is_device_invalidated`]
    /// (also while no events arrive: a timeout polls the padding).
    pub fn run_capture(&self, stop: &AtomicBool, mut on_audio: impl FnMut(&[i16])) -> Result<()> {
        let capture: IAudioCaptureClient = unsafe { self.client.GetService()? };
        let fmt = self.info.format;
        let block = fmt.block_align();
        // Allocated once, before the realtime loop.
        let mut mono = vec![0i16; self.info.buffer_frames as usize];
        // N3: device rate other than 48 kHz (never in default behaviour).
        let mut resampler = self.resampler(false);
        let mut mono48 = match &resampler {
            Some(_) => vec![0i16; self.info.internal_frames(self.info.buffer_frames) as usize + 8],
            None => Vec::new(),
        };

        unsafe { self.client.Start()? };
        while !stop.load(Ordering::Relaxed) {
            if !self.wait() {
                // No event for 200 ms: an unplugged device stops signalling,
                // so poke it to surface AUDCLNT_E_DEVICE_INVALIDATED.
                unsafe { self.client.GetCurrentPadding()? };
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
                match resampler.as_mut() {
                    None => on_audio(&mono[..n]),
                    Some(rs) => {
                        let (_, made) = rs.process(&mono[..n], &mut mono48);
                        if made > 0 {
                            on_audio(&mono48[..made]);
                        }
                    }
                }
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
    ///
    /// **Exclusive mode** ([`ShareMode::Exclusive`]): event-driven exclusive
    /// render is a ping-pong buffer and every event must deliver exactly
    /// `buffer_frames` (= `period_frames`); `GetCurrentPadding` is not used
    /// for sizing. `fill` is therefore always called with
    /// `out.len() == buffer_frames` and `padding == 0`; if it returns fewer
    /// frames, the rest of the period is submitted as silence (an audible
    /// gap, so fill everything you can).
    ///
    /// Returns an error satisfying [`is_device_invalidated`] when the device
    /// disappears.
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
        // N3: device rate other than 48 kHz (never in default behaviour):
        // `fill` writes 48 kHz into `mono48`, resampled into `mono`.
        let mut resampler = self.resampler(true);
        let mut mono48 = match &resampler {
            Some(_) => vec![0i16; self.info.internal_frames(total) as usize + 8],
            None => Vec::new(),
        };
        let late = self.late_write_hns > 0 && self.mode == ShareMode::Shared;
        let mut late_wakes = 0u64;
        // Adaptive delay (latency model, N4): a miss moves the write 0.5 ms
        // earlier (never below 1 ms after the event); 2000 clean passes in a
        // row move it 0.1 ms back towards the configured optimum. Keeps the
        // ~7 ms gain on a quiet PC and stays safe under gaming DPC spikes.
        let mut delay_hns = self.late_write_hns;
        let mut min_delay_hns = self.late_write_hns;
        let mut clean_passes = 0u32;

        // Pre-roll one period of silence so the first event has something to play.
        unsafe {
            let pre = self.info.period_frames.min(total);
            render.GetBuffer(pre)?;
            render.ReleaseBuffer(pre, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            self.client.Start()?;
        }
        // Ping-pong exclusive (event-driven); a polling exclusive stream (N3)
        // is sized by its padding like a shared one.
        let exclusive = self.mode == ShareMode::Exclusive && !self.polling;
        while !stop.load(Ordering::Relaxed) {
            if !self.wait() {
                // See run_capture: surfaces AUDCLNT_E_DEVICE_INVALIDATED.
                unsafe { self.client.GetCurrentPadding()? };
                continue;
            }
            if late {
                // N3 late write: wait until just before the engine's next
                // pass. If the engine passed meanwhile (padding dropped), we
                // woke too late: count it and swallow that pass's event so
                // the next wait lines up with the engine again.
                let before = unsafe { self.client.GetCurrentPadding()? };
                if let Some(t) = &self.late_timer {
                    super::nova_win::arm_timer(t, delay_hns);
                    unsafe { WaitForSingleObject(t.0, 50) };
                }
                late_wakes += 1;
                let after = unsafe { self.client.GetCurrentPadding()? };
                if after < before {
                    self.late_misses.fetch_add(1, Ordering::Relaxed);
                    unsafe { WaitForSingleObject(self.event.0, 0) };
                    delay_hns = (delay_hns - 5_000).max(10_000);
                    min_delay_hns = min_delay_hns.min(delay_hns);
                    clean_passes = 0;
                } else {
                    clean_passes += 1;
                    if clean_passes >= 2000 {
                        clean_passes = 0;
                        delay_hns = (delay_hns + 1_000).min(self.late_write_hns);
                    }
                }
            }
            let (padding, room) = if exclusive {
                (0, total as usize)
            } else {
                let padding = unsafe { self.client.GetCurrentPadding()? };
                (padding, (total - padding) as usize)
            };
            let n = match resampler.as_mut() {
                None => {
                    let mut n = fill(&mut mono[..room], padding).min(room);
                    if exclusive {
                        mono[n..room].fill(0);
                        n = room;
                    }
                    n
                }
                Some(rs) => {
                    // 48 kHz frames that make exactly `room` device frames
                    // (exclusive) or at most `room` (polling).
                    let k = rs.input_for_output(room).min(mono48.len());
                    let pad48 = self.info.internal_frames(padding);
                    let m = fill(&mut mono48[..k], pad48).min(k);
                    if exclusive {
                        mono48[m..k].fill(0);
                        let (_, made) = rs.process(&mono48[..k], &mut mono[..room]);
                        mono[made..room].fill(0);
                        room
                    } else {
                        rs.process(&mono48[..m], &mut mono[..room]).1
                    }
                }
            };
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
        if late {
            // After the realtime loop: logging is fine here.
            crate::logfile::line(format!(
                "[nova] laat schrijven (start {:.1} ms na event, eind {:.1} ms, laagst {:.1} ms): {} van {} rondes te laat",
                self.late_write_hns as f64 / 10_000.0,
                delay_hns as f64 / 10_000.0,
                min_delay_hns as f64 / 10_000.0,
                self.late_misses.load(Ordering::Relaxed),
                late_wakes,
            ));
        }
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

/// Dutch tray notice for a chosen device that was not found.
pub fn fallback_notice(dir: Direction) -> &'static str {
    match dir {
        Direction::Capture => "Gekozen microfoon niet gevonden, Windows-standaard gebruikt.",
        Direction::Render => "Gekozen uitvoerapparaat niet gevonden, Windows-standaard gebruikt.",
    }
}

/// Opens `device_id` (or the default) for `dir`; with `low_latency` it tries
/// exclusive mode first and, if [`exclusive_unavailable`] says so, reopens in
/// shared mode. Returns the endpoint plus a Dutch tray notice describing any
/// fallback (chosen device → default and/or exclusive → shared), or `None`.
/// Must be called on a thread that holds a [`ComGuard`].
pub fn open_with_fallback(
    dir: Direction,
    device_id: Option<&str>,
    low_latency: bool,
) -> Result<(Endpoint, Option<String>)> {
    open_with_options(dir, device_id, low_latency, &NovaOptions::default())
}

/// [`open_with_fallback`] plus the N3 experiment hooks in `opts`. With
/// `NovaOptions::default()` (all experiments off) it is exactly
/// [`open_with_fallback`]'s behaviour.
///
/// Order: pick the device (optionally a real endpoint instead of a
/// Sonar/virtual one), optionally log the capability report, try the
/// standard exclusive open, then (only after that failed) the exclusive
/// fallback variants, then shared mode (optionally with RAW / per-format
/// periods / late write).
pub fn open_with_options(
    dir: Direction,
    device_id: Option<&str>,
    low_latency: bool,
    opts: &NovaOptions,
) -> Result<(Endpoint, Option<String>)> {
    let (device, fell_back_to_default) = resolve_device(dir, device_id)?;
    let mut nova_notices: Vec<String> = Vec::new();
    let device = if opts.avoid_virtual {
        match super::nova_win::real_endpoint_for(dir, &device) {
            Some((real, note)) => {
                nova_notices.push(note);
                real
            }
            None => device,
        }
    } else {
        device
    };
    if opts.diagnose {
        super::nova_win::diagnose(dir, &device);
    }
    let mut exclusive_notice = None;
    let open = |mode| Endpoint::open_device(&device, mode, opts);
    let ep = if low_latency {
        match open(ShareMode::Exclusive) {
            Ok(ep) => ep,
            Err(e) => match exclusive_unavailable(&e) {
                Some(why) => {
                    // Format/period refusals only: another app holding the
                    // device or the user's "no exclusive" setting cannot be
                    // fixed by trying other formats.
                    let fallback = if opts.any_exclusive_fallback()
                        && why == ExclusiveUnavailable::UnsupportedFormat
                    {
                        super::nova_win::open_exclusive_fallback(dir, &device, opts, &e)
                    } else {
                        Err(String::new())
                    };
                    match fallback {
                        Ok((ep, note)) => {
                            nova_notices.push(note);
                            ep
                        }
                        Err(note) => {
                            // The technical reason goes along into the log: it
                            // tells whether a format, the period or another
                            // app was the problem.
                            exclusive_notice =
                                Some(format!("{} [{dir:?}: {e}]{note}", why.notice()));
                            open(ShareMode::Shared)?
                        }
                    }
                }
                None => return Err(e),
            },
        }
    } else {
        open(ShareMode::Shared)?
    };
    let mut ep = ep;
    ep.fell_back_to_default = fell_back_to_default;
    let notices: Vec<String> = ep
        .fell_back_to_default
        .then(|| fallback_notice(dir).to_string())
        .into_iter()
        .chain(exclusive_notice)
        .chain(nova_notices)
        .collect();
    let notice = (!notices.is_empty()).then(|| notices.join(" "));
    Ok((ep, notice))
}

/// Spawns a thread that initialises COM + MMCSS, opens the default device for
/// `dir` in shared mode, sends its [`EndpointInfo`] (or the error) over
/// `info_tx`, then runs `body` until it returns.
pub fn spawn_audio_thread<F>(
    dir: Direction,
    info_tx: mpsc::Sender<std::result::Result<EndpointInfo, String>>,
    body: F,
) -> thread::JoinHandle<()>
where
    F: FnOnce(&Endpoint) -> windows::core::Result<()> + Send + 'static,
{
    spawn_audio_thread_with(
        dir,
        None,
        false,
        info_tx,
        |ep, _notice| ep.info.clone(),
        body,
    )
}

/// Like [`spawn_audio_thread`], but opens `device_id` / `low_latency` via
/// [`open_with_fallback`] and sends `report(&endpoint, notice)` over
/// `info_tx` once the device is open.
pub fn spawn_audio_thread_with<T, R, F>(
    dir: Direction,
    device_id: Option<String>,
    low_latency: bool,
    info_tx: mpsc::Sender<std::result::Result<T, String>>,
    report: R,
    body: F,
) -> thread::JoinHandle<()>
where
    T: Send + 'static,
    R: FnOnce(&Endpoint, Option<String>) -> T + Send + 'static,
    F: FnOnce(&Endpoint) -> windows::core::Result<()> + Send + 'static,
{
    spawn_audio_thread_opts(
        dir,
        device_id,
        low_latency,
        NovaOptions::default(),
        info_tx,
        report,
        body,
    )
}

/// [`spawn_audio_thread_with`] with the N3 experiment options (opens via
/// [`open_with_options`]).
pub fn spawn_audio_thread_opts<T, R, F>(
    dir: Direction,
    device_id: Option<String>,
    low_latency: bool,
    opts: NovaOptions,
    info_tx: mpsc::Sender<std::result::Result<T, String>>,
    report: R,
    body: F,
) -> thread::JoinHandle<()>
where
    T: Send + 'static,
    R: FnOnce(&Endpoint, Option<String>) -> T + Send + 'static,
    F: FnOnce(&Endpoint) -> windows::core::Result<()> + Send + 'static,
{
    thread::Builder::new()
        .name(format!("{dir:?}").to_lowercase())
        .spawn(move || {
            let result = (|| {
                let _com = ComGuard::new()?;
                let _mmcss = MmcssGuard::pro_audio();
                let (ep, notice) =
                    open_with_options(dir, device_id.as_deref(), low_latency, &opts)?;
                let _ = info_tx.send(Ok(report(&ep, notice)));
                body(&ep)
            })();
            if let Err(e) = result {
                let _ = info_tx.send(Err(format!("{dir:?}: {e}")));
                eprintln!("{dir:?}-thread gestopt: {e}");
            }
        })
        .expect("spawn audio thread")
}
