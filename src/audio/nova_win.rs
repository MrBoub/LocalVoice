//! Windows side of the Arctis Nova 5 experiments (night run N3, spec D17).
//! Portable logic and the background live in `nova.rs`; the hooks in
//! `wasapi.rs` call into this file only when a `nova_*` experiment is on.
//!
//! Everything here runs while a device is being opened (on the audio thread
//! before its realtime loop, or never), so it may allocate and write to the
//! log file. The realtime loops only use [`arm_timer`].
//!
//! Every variant logs what the driver accepted or refused, with HRESULT
//! names, formats and periods, as `[nova ...]` / `[diag ...]` lines in
//! `localvoice.log`, so the morning test on PC2 yields a pasteable report.

use std::sync::atomic::AtomicU64;

use windows::core::{Interface, Result, GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_DeviceInterface_FriendlyName, PKEY_Device_EnumeratorName,
};
use windows::Win32::Foundation::{PROPERTYKEY, S_FALSE, S_OK};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, SetWaitableTimer, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
    TIMER_ALL_ACCESS,
};
use windows::Win32::System::Variant::VT_BLOB;

use super::convert::{DeviceFormat, SampleFormat};
use super::exclusive::{aligned_period_hns, hns_to_frames, FormatCandidate, EXCLUSIVE_CANDIDATES};
use super::nova::{
    hresult_label, is_virtual_endpoint, late_write_delay_hns, oversize_ratio, period_ladder_hns,
    pick_real_endpoint, sweep_formats, EndpointFacts, FormatSpec, NovaOptions, WaveTag,
};
use super::wasapi::{
    activate_exclusive_client, candidate_format, device_id, enumerator, float_format, flow,
    friendly_name, native_format, parse_format, set_game_chat, Direction, Endpoint, EndpointInfo,
    EventHandle, ShareMode, INTERNAL_RATE,
};

/// `PKEY_Devices_AudioDevice_RawProcessingSupported` (mmdeviceapi.h); the
/// `windows` crate only exposes it behind an unrelated feature.
const PKEY_RAW_PROCESSING_SUPPORTED: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x8943b373_388c_4395_b557_bc6dbaffafdb),
    pid: 2,
};

/// Upper bound on real `Initialize` attempts in one fallback run, so a
/// misbehaving driver cannot stall the audio start for long.
const MAX_INIT_ATTEMPTS: usize = 40;
/// Formats (accepted by `IsFormatSupported`) that get `Initialize` attempts.
const MAX_INIT_FORMATS: usize = 6;

fn err_label(e: &windows::core::Error) -> String {
    hresult_label(e.code().0 as u32)
}

fn hr_label(h: HRESULT) -> String {
    hresult_label(h.0 as u32)
}

fn log_lines(prefix: &str, lines: &[String]) {
    for l in lines {
        crate::logfile::line(format!("{prefix} {l}"));
    }
}

// ---------------------------------------------------------------- timers --

/// A waitable timer (high resolution where available, Windows 10 1803+).
pub(super) fn create_timer() -> Result<EventHandle> {
    let h = unsafe {
        CreateWaitableTimerExW(
            None,
            PCWSTR::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
    }
    .or_else(|_| unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0) })?;
    Ok(EventHandle(h))
}

/// Arms `timer` to fire once, `hns` (100 ns) from now. Realtime-safe.
pub(super) fn arm_timer(timer: &EventHandle, hns: i64) {
    let due = -hns.max(1);
    unsafe {
        let _ = SetWaitableTimer(timer.0, &due, 0, None, None, false);
    }
}

/// `nova_shared_late_write`: configures `ep` (a shared, event-driven stream)
/// to write `late_write_delay_hns` after each event. Logged in the detail.
pub(super) fn enable_late_write(ep: &mut Endpoint) {
    let delay = late_write_delay_hns(ep.info.period_frames, ep.info.format.sample_rate);
    let note = if delay == 0 {
        "laat schrijven: uit (periode < 5 ms)".to_string()
    } else {
        match create_timer() {
            Ok(t) => {
                ep.late_timer = Some(t);
                ep.late_write_hns = delay;
                format!("laat schrijven: {:.1} ms na event", delay as f64 / 10_000.0)
            }
            Err(e) => format!("laat schrijven: geen timer ({})", err_label(&e)),
        }
    };
    append_detail(&mut ep.info, &note);
}

fn append_detail(info: &mut EndpointInfo, note: &str) {
    if info.detail.is_empty() {
        info.detail = note.to_string();
    } else {
        info.detail = format!("{}; {note}", info.detail);
    }
}

// ---------------------------------------------------------------- formats --

/// WAVEFORMATEX(TENSIBLE) for `spec`. For [`WaveTag::Plain`] only the
/// `Format` part is meaningful (`cbSize` 0); pass `&w.Format`.
fn wave_format(spec: &FormatSpec) -> WAVEFORMATEXTENSIBLE {
    let mut w = candidate_format(spec.cand, spec.rate);
    match spec.tag {
        WaveTag::Extensible => w.dwChannelMask = spec.mask,
        WaveTag::Plain => {
            w.Format.wFormatTag = if spec.cand.is_float() {
                WAVE_FORMAT_IEEE_FLOAT as u16
            } else {
                WAVE_FORMAT_PCM as u16
            };
            w.Format.cbSize = 0;
        }
    }
    w
}

/// Human-readable WAVEFORMATEX(TENSIBLE), e.g. for the mix format.
unsafe fn describe_wfx(ptr: *const WAVEFORMATEX) -> String {
    if ptr.is_null() {
        return "<geen>".into();
    }
    let wf = std::ptr::read_unaligned(ptr);
    let tag = wf.wFormatTag as u32;
    let (rate, ch, bits, block) = (
        wf.nSamplesPerSec,
        wf.nChannels,
        wf.wBitsPerSample,
        wf.nBlockAlign,
    );
    let base = format!("{rate} Hz, {ch} ch, {bits} bit, blok {block}");
    if tag == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        let ext = std::ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE);
        let sub: GUID = ext.SubFormat;
        let sub = if sub == KSDATAFORMAT_SUBTYPE_PCM {
            "PCM".to_string()
        } else if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            "FLOAT".to_string()
        } else {
            format!("{sub:?}")
        };
        let valid = ext.Samples.wValidBitsPerSample;
        let mask = ext.dwChannelMask;
        format!("{base}, EXTENSIBLE {sub}, geldig {valid} bit, masker 0x{mask:x}")
    } else if tag == WAVE_FORMAT_PCM {
        format!("{base}, PCM")
    } else if tag == WAVE_FORMAT_IEEE_FLOAT {
        format!("{base}, IEEE_FLOAT")
    } else {
        format!("{base}, tag 0x{tag:x}")
    }
}

unsafe fn prop_string(device: &IMMDevice, key: &PROPERTYKEY) -> Option<String> {
    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let value = store.GetValue(key).ok()?;
    let s = value.to_string();
    (!s.is_empty()).then_some(s)
}

/// A WAVEFORMATEX stored as VT_BLOB property, described.
unsafe fn prop_format(device: &IMMDevice, key: &PROPERTYKEY) -> String {
    let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
        return "<onleesbaar>".into();
    };
    let Ok(value) = store.GetValue(key) else {
        return "<onleesbaar>".into();
    };
    let raw = &value.Anonymous.Anonymous;
    if raw.vt != VT_BLOB {
        return "<geen>".into();
    }
    let blob = raw.Anonymous.blob;
    if blob.pBlobData.is_null() || (blob.cbSize as usize) < std::mem::size_of::<WAVEFORMATEX>() {
        return "<leeg>".into();
    }
    let ptr = blob.pBlobData as *const WAVEFORMATEX;
    let wf = std::ptr::read_unaligned(ptr);
    if wf.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE
        && (blob.cbSize as usize) < std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
    {
        return "<afgekapt>".into();
    }
    describe_wfx(ptr)
}

unsafe fn facts(device: &IMMDevice) -> EndpointFacts {
    EndpointFacts {
        id: device_id(device).unwrap_or_default(),
        name: friendly_name(device).unwrap_or_else(|_| "<onbekend>".into()),
        adapter: prop_string(device, &PKEY_DeviceInterface_FriendlyName).unwrap_or_default(),
    }
}

unsafe fn active_endpoints(dir: Direction) -> Vec<EndpointFacts> {
    let Ok(en) = enumerator() else {
        return Vec::new();
    };
    let Ok(col) = en.EnumAudioEndpoints(flow(dir), DEVICE_STATE_ACTIVE) else {
        return Vec::new();
    };
    let n = col.GetCount().unwrap_or(0);
    (0..n)
        .filter_map(|i| col.Item(i).ok())
        .map(|d| facts(&d))
        .collect()
}

// ------------------------------------------------------ virtual endpoints --

/// `nova_avoid_virtual`: when `device` is a Sonar/virtual endpoint and
/// exactly one real SteelSeries endpoint exists for `dir`, that device plus
/// a Dutch notice. Logs its decision either way.
pub(super) fn real_endpoint_for(dir: Direction, device: &IMMDevice) -> Option<(IMMDevice, String)> {
    unsafe {
        let current = facts(device);
        let all = active_endpoints(dir);
        let virt = is_virtual_endpoint(&current.name, &current.adapter);
        let pick = pick_real_endpoint(&current, &all);
        crate::logfile::line(format!(
            "[nova {dir:?}] echte headset i.p.v. Sonar: huidig \"{}\" ({}) is {}; {}",
            current.name,
            current.adapter,
            if virt { "virtueel" } else { "echt" },
            match &pick {
                Some(id) => format!("wissel naar {id}"),
                None if virt => "geen eenduidig echt SteelSeries-endpoint gevonden".into(),
                None => "niets te doen".into(),
            }
        ));
        let id = pick?;
        let real = enumerator()
            .ok()?
            .GetDevice(&HSTRING::from(id.as_str()))
            .ok()?;
        let real_name = friendly_name(&real).unwrap_or_default();
        Some((
            real,
            format!(
                "Nova 5-experiment: virtueel apparaat \"{}\" vervangen door \"{real_name}\".",
                current.name
            ),
        ))
    }
}

// ------------------------------------------------------------ exclusive --

/// One exclusive `Initialize` outcome (client released by the caller).
struct ExclusiveOpen {
    client: IAudioClient,
    buffer_frames: u32,
    period_hns: i64,
    notes: Vec<String>,
}

/// Activates a client for an exclusive attempt; `category` = tag GameChat
/// as the standard path does (a driver might reject that category).
unsafe fn activate(device: &IMMDevice, category: bool) -> Result<IAudioClient> {
    if category {
        activate_exclusive_client(device)
    } else {
        device.Activate(CLSCTX_ALL, None)
    }
}

/// Initialises an exclusive stream for `spec` at `period_hns`: event-driven
/// (buffer == period, aligned retry, UAC1 oversize-buffer correction) or,
/// with `polling`, push mode with a buffer of 4 periods.
unsafe fn init_exclusive(
    device: &IMMDevice,
    spec: &FormatSpec,
    period_hns: i64,
    polling: bool,
    category: bool,
) -> Result<ExclusiveOpen> {
    let wfx = wave_format(spec);
    let (flags, buffer_of) = if polling {
        (0u32, 4i64)
    } else {
        (AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 1i64)
    };
    let init = |client: &IAudioClient, period: i64| {
        client.Initialize(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            flags,
            period * buffer_of,
            period,
            &wfx.Format,
            None,
        )
    };
    let mut notes = Vec::new();
    let mut client = activate(device, category)?;
    let mut period = period_hns;
    match init(&client, period) {
        Ok(()) => {}
        Err(e) if !polling && e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
            let frames = client.GetBufferSize()?;
            drop(client);
            client = activate(device, category)?;
            period = aligned_period_hns(frames, spec.rate);
            notes.push(format!("uitgelijnd naar {frames} frames"));
            init(&client, period)?;
        }
        Err(e) => return Err(e),
    }
    let mut frames = client.GetBufferSize()?;
    if !polling {
        let requested = hns_to_frames(period, spec.rate);
        if let Some(ratio) = oversize_ratio(requested, frames) {
            // PortAudio: UAC1 devices may get 8x the requested buffer in
            // exclusive mode; ask for period/ratio to land on the request.
            notes.push(format!("buffer {frames} = {ratio}x verzoek {requested}"));
            let smaller = aligned_period_hns((requested / ratio).max(1), spec.rate);
            if let Ok(c2) = activate(device, category) {
                match init(&c2, smaller) {
                    Ok(()) => {
                        let f2 = c2.GetBufferSize().unwrap_or(frames);
                        notes.push(format!("gecorrigeerd: buffer {f2}"));
                        client = c2;
                        frames = f2;
                        period = smaller;
                    }
                    Err(e) => notes.push(format!("correctie mislukt: {}", err_label(&e))),
                }
            }
        }
    }
    Ok(ExclusiveOpen {
        client,
        buffer_frames: frames,
        period_hns: period,
        notes,
    })
}

/// Turns a successful [`init_exclusive`] into a running-ready [`Endpoint`].
unsafe fn exclusive_endpoint(
    device: &IMMDevice,
    spec: &FormatSpec,
    open: ExclusiveOpen,
    polling: bool,
    detail: String,
) -> Result<Endpoint> {
    let (event, poll_hns, period_frames) = if polling {
        let t = create_timer()?;
        let period_frames = hns_to_frames(open.period_hns, spec.rate).min(open.buffer_frames);
        (t, (open.period_hns / 2).max(5_000), period_frames)
    } else {
        let e = EventHandle(CreateEventW(None, false, false, None)?);
        open.client.SetEventHandle(e.0)?;
        (e, 0, open.buffer_frames)
    };
    Ok(Endpoint {
        client: open.client,
        event,
        info: EndpointInfo {
            name: friendly_name(device).unwrap_or_else(|_| "<onbekend>".into()),
            format: DeviceFormat {
                sample_rate: spec.rate,
                channels: spec.cand.channels,
                sample: spec.cand.sample,
            },
            period_frames,
            buffer_frames: open.buffer_frames,
            low_latency: true,
            detail,
        },
        mode: ShareMode::Exclusive,
        device_id: device_id(device).unwrap_or_default(),
        fell_back_to_default: false,
        polling,
        poll_hns,
        late_write_hns: 0,
        late_timer: None,
        late_misses: AtomicU64::new(0),
    })
}

/// Formats the standard exclusive path tries, as [`FormatSpec`]s.
fn standard_specs(native: Option<(u32, FormatCandidate)>) -> Vec<FormatSpec> {
    native
        .filter(|(rate, _)| *rate == INTERNAL_RATE)
        .map(|(_, c)| c)
        .into_iter()
        .chain(EXCLUSIVE_CANDIDATES)
        .map(|c| FormatSpec::standard(INTERNAL_RATE, c))
        .collect()
}

unsafe fn native_spec(device: &IMMDevice) -> Option<(u32, FormatCandidate)> {
    native_format(device).map(|(f, c)| (f.sample_rate, c))
}

/// `IsFormatSupported(EXCLUSIVE)` for every spec; `(spec, hresult)`.
unsafe fn probe_exclusive(
    client: &IAudioClient,
    specs: &[FormatSpec],
) -> Vec<(FormatSpec, HRESULT)> {
    specs
        .iter()
        .map(|s| {
            let w = wave_format(s);
            (
                *s,
                client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &w.Format, None),
            )
        })
        .collect()
}

/// Groups probe results: accepted formats in full, refusals counted per
/// HRESULT with a few examples.
fn summarize_probe(results: &[(FormatSpec, HRESULT)]) -> Vec<String> {
    let ok: Vec<String> = results
        .iter()
        .filter(|(_, h)| *h == S_OK)
        .map(|(s, _)| s.describe())
        .collect();
    let mut lines = vec![format!(
        "IsFormatSupported(EXCLUSIVE): {} van {} geaccepteerd{}",
        ok.len(),
        results.len(),
        if ok.is_empty() {
            String::new()
        } else {
            format!(": {}", ok.join(", "))
        }
    )];
    let mut codes: Vec<HRESULT> = Vec::new();
    for (_, h) in results {
        if *h != S_OK && !codes.contains(h) {
            codes.push(*h);
        }
    }
    for code in codes {
        let refused: Vec<String> = results
            .iter()
            .filter(|(_, h)| *h == code)
            .map(|(s, _)| s.describe())
            .collect();
        let examples = refused
            .iter()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "  {}: {} formaten (bijv. {examples})",
            hr_label(code),
            refused.len()
        ));
    }
    lines
}

/// One planned `Initialize` attempt.
#[derive(Clone, Copy)]
struct Attempt {
    spec: FormatSpec,
    period_hns: i64,
    polling: bool,
    category: bool,
}

impl Attempt {
    fn describe(&self) -> String {
        format!(
            "{} {} {:.2} ms{}",
            self.spec.describe(),
            if self.polling { "polling" } else { "event" },
            self.period_hns as f64 / 10_000.0,
            if self.category {
                ""
            } else {
                " zonder categorie"
            }
        )
    }
}

/// The attempts of an exclusive fallback run for the accepted `formats`.
fn plan_attempts(
    formats: &[FormatSpec],
    min_hns: i64,
    default_hns: i64,
    opts: &NovaOptions,
) -> Vec<Attempt> {
    let periods = period_ladder_hns(min_hns, default_hns, opts.excl_period_ladder);
    // Event-driven at the minimum with the standard format list is exactly
    // what already failed; only repeat event attempts when the sweep or the
    // ladder adds something.
    let event = opts.excl_sweep || opts.excl_period_ladder;
    let mut out = Vec::new();
    for &spec in formats.iter().take(MAX_INIT_FORMATS) {
        let a = |period_hns, polling, category| Attempt {
            spec,
            period_hns,
            polling,
            category,
        };
        if event {
            for &p in &periods {
                out.push(a(p, false, true));
            }
            if opts.excl_sweep {
                out.push(a(min_hns, false, false));
            }
        }
        if opts.excl_polling {
            out.push(a(min_hns, true, true));
            if opts.excl_period_ladder && default_hns > min_hns {
                out.push(a(default_hns, true, true));
            }
        }
    }
    out.truncate(MAX_INIT_ATTEMPTS);
    out
}

/// Exclusive fallback variants (`nova_excl_sweep`, `nova_excl_period_ladder`,
/// `nova_excl_polling`) after the standard exclusive open of `device` failed
/// with `first`. `Ok((endpoint, notice))` on success; `Err(suffix)` with a
/// short summary for the existing fallback notice otherwise. Logs all
/// formats tried and every `Initialize` result.
pub(super) fn open_exclusive_fallback(
    dir: Direction,
    device: &IMMDevice,
    opts: &NovaOptions,
    first: &windows::core::Error,
) -> std::result::Result<(Endpoint, String), String> {
    let prefix = format!("[nova {dir:?}]");
    let mut lines = vec![format!(
        "standaard exclusive mislukt: {} ({first}); varianten: sweep={}, perioden={}, polling={}",
        err_label(first),
        opts.excl_sweep,
        opts.excl_period_ladder,
        opts.excl_polling
    )];
    let result = unsafe { fallback_inner(device, opts, &mut lines) };
    match &result {
        Ok((_, a)) => lines.push(format!("GELUKT: {}", a.describe())),
        Err(_) => lines.push("geen enkele variant gelukt; terug naar gedeelde modus".into()),
    }
    log_lines(&prefix, &lines);
    match result {
        Ok((ep, a)) => Ok((
            ep,
            format!(
                "Nova 5-experiment: exclusive gelukt met {} (periode {:.2} ms).",
                a.describe(),
                a.period_hns as f64 / 10_000.0
            ),
        )),
        Err(summary) => Err(format!(" | Nova 5-experimenten: {summary} (zie log)")),
    }
}

unsafe fn fallback_inner(
    device: &IMMDevice,
    opts: &NovaOptions,
    lines: &mut Vec<String>,
) -> std::result::Result<(Endpoint, Attempt), String> {
    let probe = activate(device, true).map_err(|e| format!("activeren: {}", err_label(&e)))?;
    let (mut def_hns, mut min_hns) = (0i64, 0i64);
    if let Err(e) = probe.GetDevicePeriod(Some(&mut def_hns), Some(&mut min_hns)) {
        lines.push(format!("GetDevicePeriod: {}", err_label(&e)));
        (def_hns, min_hns) = (100_000, 30_000);
    }
    lines.push(format!(
        "apparaatperiode: standaard {:.2} ms, minimum {:.2} ms",
        def_hns as f64 / 10_000.0,
        min_hns as f64 / 10_000.0
    ));
    let native = native_spec(device);
    let specs = if opts.excl_sweep {
        sweep_formats(native)
    } else {
        standard_specs(native)
    };
    let results = probe_exclusive(&probe, &specs);
    drop(probe);
    lines.extend(summarize_probe(&results));
    let mut accepted: Vec<FormatSpec> = results
        .iter()
        .filter(|(_, h)| *h == S_OK)
        .map(|(s, _)| *s)
        .collect();
    if accepted.is_empty() {
        if !opts.excl_sweep {
            return Err(format!("{} formaten geweigerd", specs.len()));
        }
        // Drivers do not always answer IsFormatSupported truthfully: try
        // Initialize directly with the first standard formats.
        lines.push("geen formaat geaccepteerd; Initialize toch proberen".into());
        accepted = standard_specs(native).into_iter().take(3).collect();
    }
    let attempts = plan_attempts(&accepted, min_hns, def_hns, opts);
    let mut failures = 0;
    for a in &attempts {
        match init_exclusive(device, &a.spec, a.period_hns, a.polling, a.category) {
            Ok(open) => {
                let note = if open.notes.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", open.notes.join(", "))
                };
                lines.push(format!(
                    "Initialize {}: OK, buffer {} frames{note}",
                    a.describe(),
                    open.buffer_frames
                ));
                let mut done = *a;
                done.period_hns = open.period_hns;
                let detail = format!("exclusive via Nova 5-experiment: {}{note}", done.describe());
                match exclusive_endpoint(device, &a.spec, open, a.polling, detail) {
                    Ok(ep) => return Ok((ep, done)),
                    Err(e) => {
                        failures += 1;
                        lines.push(format!("  event/timer instellen: {}", err_label(&e)));
                    }
                }
            }
            Err(e) => {
                failures += 1;
                lines.push(format!("Initialize {}: {}", a.describe(), err_label(&e)));
            }
        }
    }
    Err(format!(
        "{} formaten getest, {} geaccepteerd, {failures} Initialize-pogingen mislukt",
        specs.len(),
        results.iter().filter(|(_, h)| *h == S_OK).count()
    ))
}

// --------------------------------------------------------------- shared --

/// Shared-mode format candidates for the per-format engine-period query:
/// the mix format (`None`), the device's native format, and common 48 kHz
/// layouts.
unsafe fn shared_candidates(device: &IMMDevice) -> Vec<(String, WAVEFORMATEXTENSIBLE)> {
    let mut out: Vec<(String, WAVEFORMATEXTENSIBLE)> = Vec::new();
    if let Some((rate, c)) = native_spec(device) {
        let s = FormatSpec::standard(rate, c);
        out.push((format!("apparaatformaat {}", s.describe()), wave_format(&s)));
    }
    let mut stereo_float = float_format(INTERNAL_RATE, 2);
    stereo_float.dwChannelMask = 0x3;
    out.push(("48000/2ch/f32 EXT 0x3".into(), stereo_float));
    for c in [
        FormatCandidate::new(2, SampleFormat::I16, 16),
        FormatCandidate::new(1, SampleFormat::I16, 16),
        FormatCandidate::new(1, SampleFormat::F32, 32),
        FormatCandidate::new(2, SampleFormat::I24, 24),
    ] {
        let s = FormatSpec::standard(INTERNAL_RATE, c);
        out.push((s.describe(), wave_format(&s)));
    }
    out
}

/// Shared-mode engine periods in frames: (default, fundamental, min, max).
type EnginePeriods = (u32, u32, u32, u32);

/// `IsFormatSupported(SHARED)`, the engine periods for `fmt` and the
/// closest-match text.
unsafe fn shared_periods(
    client: &IAudioClient3,
    fmt: *const WAVEFORMATEX,
) -> (HRESULT, Option<EnginePeriods>, String) {
    let mut closest: *mut WAVEFORMATEX = std::ptr::null_mut();
    let supported = client.IsFormatSupported(AUDCLNT_SHAREMODE_SHARED, fmt, Some(&mut closest));
    let closest_text = if closest.is_null() {
        String::new()
    } else {
        let t = format!(", dichtstbij: {}", describe_wfx(closest));
        CoTaskMemFree(Some(closest as *const _));
        t
    };
    let (mut d, mut f, mut mn, mut mx) = (0u32, 0u32, 0u32, 0u32);
    let periods = client
        .GetSharedModeEnginePeriod(fmt, &mut d, &mut f, &mut mn, &mut mx)
        .ok()
        .map(|_| (d, f, mn, mx));
    (supported, periods, closest_text)
}

fn periods_text(p: Option<EnginePeriods>) -> String {
    match p {
        Some((d, f, mn, mx)) => format!("standaard {d}, fundamenteel {f}, min {mn}, max {mx}"),
        None => "perioden onbekend".into(),
    }
}

/// Shared stream with the N3 shared variants (`nova_shared_raw`,
/// `nova_shared_format_sweep`); returns what `Endpoint::open_device` needs.
/// Falls back to the standard shared init (on a fresh client) whenever a
/// variant is refused, so it never fails where the default would not.
pub(super) unsafe fn open_shared_variant(
    device: &IMMDevice,
    opts: &NovaOptions,
) -> Result<(IAudioClient3, DeviceFormat, u32, bool, String)> {
    let mut notes: Vec<String> = Vec::new();
    let mut options = AUDCLNT_STREAMOPTIONS_NONE;
    let new_client = |options: AUDCLNT_STREAMOPTIONS| -> Result<IAudioClient3> {
        let c: IAudioClient3 = device.Activate(CLSCTX_ALL, None)?;
        set_game_chat(&c, options)?;
        Ok(c)
    };
    let mut client: IAudioClient3 = device.Activate(CLSCTX_ALL, None)?;
    if opts.shared_raw {
        let raw = prop_string(device, &PKEY_RAW_PROCESSING_SUPPORTED).unwrap_or_else(|| "?".into());
        match set_game_chat(&client, AUDCLNT_STREAMOPTIONS_RAW) {
            Ok(()) => {
                options = AUDCLNT_STREAMOPTIONS_RAW;
                notes.push(format!(
                    "RAW aan (apparaat meldt RawProcessingSupported={raw})"
                ));
            }
            Err(e) => {
                notes.push(format!(
                    "RAW geweigerd: {} (RawProcessingSupported={raw})",
                    err_label(&e)
                ));
                set_game_chat(&client, AUDCLNT_STREAMOPTIONS_NONE)?;
            }
        }
    } else {
        set_game_chat(&client, AUDCLNT_STREAMOPTIONS_NONE)?;
    }

    if opts.shared_format_sweep {
        let mix = client.GetMixFormat()?;
        let (_, mix_periods, _) = shared_periods(&client, mix);
        CoTaskMemFree(Some(mix as *const _));
        let mix_min = mix_periods.map_or(u32::MAX, |p| p.2);
        let mut sweep = vec![format!(
            "formaat-sweep: mixformaat {}",
            periods_text(mix_periods)
        )];
        let mut best: Option<(String, WAVEFORMATEXTENSIBLE, DeviceFormat, u32)> = None;
        for (label, w) in shared_candidates(device) {
            let (sup, periods, closest) = shared_periods(&client, &w.Format);
            sweep.push(format!(
                "{label}: {} {}{closest}",
                hr_label(sup),
                periods_text(periods)
            ));
            let fmt = parse_format(&w.Format).filter(|f| f.sample_rate == INTERNAL_RATE);
            if let (true, Some(fmt), Some((_, _, mn, _))) = (sup == S_OK, fmt, periods) {
                if mn < mix_min && best.as_ref().is_none_or(|b| mn < b.3) {
                    best = Some((label, w, fmt, mn));
                }
            }
        }
        if let Some((label, w, fmt, min)) = best {
            match client.InitializeSharedAudioStream(
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                min,
                &w.Format,
                None,
            ) {
                Ok(()) => {
                    sweep.push(format!("gekozen: {label}, periode {min} frames"));
                    notes.push(sweep.join(" | "));
                    log_lines("[nova shared]", &notes);
                    return Ok((client, fmt, min, true, notes.join("; ")));
                }
                Err(e) => {
                    sweep.push(format!("{label} op {min} frames: {}", err_label(&e)));
                    client = new_client(options)?;
                }
            }
        } else {
            sweep.push("geen formaat met een kleinere periode dan het mixformaat".into());
        }
        notes.push(sweep.join(" | "));
    }

    let mix = client.GetMixFormat()?;
    let mix_fmt = parse_format(mix);
    let result = Endpoint::init(&client, mix, mix_fmt);
    CoTaskMemFree(Some(mix as *const _));
    let (format, period, low_latency, detail) = match result {
        Ok(r) => r,
        Err(e) if options == AUDCLNT_STREAMOPTIONS_RAW => {
            // RAW accepted by SetClientProperties but refused by the stream:
            // standard shared stream on a fresh client.
            notes.push(format!("RAW-stream geweigerd: {}", err_label(&e)));
            client = new_client(AUDCLNT_STREAMOPTIONS_NONE)?;
            let mix = client.GetMixFormat()?;
            let r = Endpoint::init(&client, mix, parse_format(mix));
            CoTaskMemFree(Some(mix as *const _));
            r?
        }
        Err(e) => return Err(e),
    };
    log_lines("[nova shared]", &notes);
    let detail = if detail.is_empty() {
        notes.join("; ")
    } else {
        format!("{detail}; {}", notes.join("; "))
    };
    Ok((client, format, period, low_latency, detail))
}

// ------------------------------------------------------------- diagnose --

/// `nova_diagnose`: logs a full capability report of `device` (direction
/// `dir`) as `[diag <dir>]` lines. Best effort: any failure is logged and
/// the report goes on. Opens (and immediately releases) real exclusive
/// streams, which can briefly interrupt other apps on that device.
pub(super) fn diagnose(dir: Direction, device: &IMMDevice) {
    let mut lines = Vec::new();
    unsafe { diagnose_inner(dir, device, &mut lines) };
    log_lines(&format!("[diag {dir:?}]"), &lines);
}

unsafe fn diagnose_inner(dir: Direction, device: &IMMDevice, out: &mut Vec<String>) {
    let f = facts(device);
    out.push(format!(
        "=== apparaatrapport (LocalVoice {}) ===",
        env!("CARGO_PKG_VERSION")
    ));
    out.push(format!(
        "endpoint \"{}\", adapter \"{}\", id {}",
        f.name, f.adapter, f.id
    ));
    out.push(format!(
        "virtueel (Sonar e.d.): {}; enumerator {}; vormfactor {}; RAW ondersteund {}; event-modus {}",
        if is_virtual_endpoint(&f.name, &f.adapter) {
            "JA"
        } else {
            "nee"
        },
        prop_string(device, &PKEY_Device_EnumeratorName).unwrap_or_else(|| "?".into()),
        prop_string(device, &PKEY_AudioEndpoint_FormFactor).unwrap_or_else(|| "?".into()),
        prop_string(device, &PKEY_RAW_PROCESSING_SUPPORTED).unwrap_or_else(|| "?".into()),
        prop_string(device, &PKEY_AudioEndpoint_Supports_EventDriven_Mode)
            .unwrap_or_else(|| "?".into()),
    ));
    for e in active_endpoints(dir) {
        out.push(format!(
            "  actief endpoint: \"{}\" / \"{}\"{}",
            e.name,
            e.adapter,
            if is_virtual_endpoint(&e.name, &e.adapter) {
                " [virtueel]"
            } else {
                ""
            }
        ));
    }
    out.push(format!(
        "apparaatformaat (engine): {}",
        prop_format(device, &PKEY_AudioEngine_DeviceFormat)
    ));
    out.push(format!(
        "OEM-formaat: {}",
        prop_format(device, &PKEY_AudioEngine_OEMFormat)
    ));

    let client = match activate(device, true) {
        Ok(c) => c,
        Err(e) => {
            out.push(format!("Activate: {}", err_label(&e)));
            return;
        }
    };
    let (mut def_hns, mut min_hns) = (0i64, 0i64);
    match client.GetDevicePeriod(Some(&mut def_hns), Some(&mut min_hns)) {
        Ok(()) => out.push(format!(
            "GetDevicePeriod: standaard {def_hns} x100ns ({:.2} ms), minimum {min_hns} x100ns ({:.2} ms)",
            def_hns as f64 / 10_000.0,
            min_hns as f64 / 10_000.0
        )),
        Err(e) => out.push(format!("GetDevicePeriod: {}", err_label(&e))),
    }

    // Shared mode: mix format and engine periods per format.
    match client.cast::<IAudioClient3>() {
        Ok(c3) => {
            if let Ok(mix) = c3.GetMixFormat() {
                let (_, p, _) = shared_periods(&c3, mix);
                out.push(format!(
                    "gedeeld mixformaat: {} | {}",
                    describe_wfx(mix),
                    periods_text(p)
                ));
                CoTaskMemFree(Some(mix as *const _));
            }
            let mut cur_fmt = std::ptr::null_mut();
            let mut cur = 0u32;
            match c3.GetCurrentSharedModeEnginePeriod(&mut cur_fmt, &mut cur) {
                Ok(()) => out.push(format!(
                    "engine nu: periode {cur} frames, formaat {}",
                    describe_wfx(cur_fmt)
                )),
                Err(e) => out.push(format!(
                    "GetCurrentSharedModeEnginePeriod: {}",
                    err_label(&e)
                )),
            }
            if !cur_fmt.is_null() {
                CoTaskMemFree(Some(cur_fmt as *const _));
            }
            for (label, w) in shared_candidates(device) {
                let (sup, p, closest) = shared_periods(&c3, &w.Format);
                out.push(format!(
                    "gedeeld {label}: {} | {}{closest}",
                    hr_label(sup),
                    periods_text(p)
                ));
            }
        }
        Err(e) => out.push(format!("IAudioClient3: {}", err_label(&e))),
    }
    // RAW mode on a fresh client: accepted? which periods?
    match device.Activate::<IAudioClient3>(CLSCTX_ALL, None) {
        Ok(c3) => match set_game_chat(&c3, AUDCLNT_STREAMOPTIONS_RAW) {
            Ok(()) => {
                if let Ok(mix) = c3.GetMixFormat() {
                    let (_, p, _) = shared_periods(&c3, mix);
                    out.push(format!(
                        "RAW-modus: geaccepteerd | mixformaat {}",
                        periods_text(p)
                    ));
                    CoTaskMemFree(Some(mix as *const _));
                }
            }
            Err(e) => out.push(format!("RAW-modus: {}", err_label(&e))),
        },
        Err(e) => out.push(format!("RAW-modus Activate: {}", err_label(&e))),
    }

    // Exclusive mode: the full format matrix.
    let native = native_spec(device);
    let specs = sweep_formats(native);
    let results = probe_exclusive(&client, &specs);
    drop(client);
    out.extend(summarize_probe(&results));
    for (s, h) in &results {
        if *h != S_OK && *h != AUDCLNT_E_UNSUPPORTED_FORMAT && *h != S_FALSE {
            // Unusual answers in full (they say more than "format").
            out.push(format!("  {}: {}", s.describe(), hr_label(*h)));
        }
    }

    // Real Initialize trials (exclusive streams, released at once).
    let mut accepted: Vec<FormatSpec> = results
        .iter()
        .filter(|(_, h)| *h == S_OK)
        .map(|(s, _)| *s)
        .take(3)
        .collect();
    if accepted.is_empty() {
        accepted = standard_specs(native).into_iter().take(2).collect();
        out.push("geen exclusive-formaat geaccepteerd; Initialize toch geprobeerd met:".into());
    }
    let min_hns = if min_hns > 0 { min_hns } else { 30_000 };
    let def_hns = if def_hns > 0 { def_hns } else { 100_000 };
    for spec in &accepted {
        let mut trials = vec![
            (min_hns, false, true),
            (min_hns, true, true),
            (min_hns, false, false),
        ];
        if def_hns != min_hns {
            trials.insert(1, (def_hns, false, true));
        }
        for (period, polling, category) in trials {
            let a = Attempt {
                spec: *spec,
                period_hns: period,
                polling,
                category,
            };
            let text = match init_exclusive(device, spec, period, polling, category) {
                Ok(open) => format!(
                    "OK, buffer {} frames, periode {:.2} ms{}",
                    open.buffer_frames,
                    open.period_hns as f64 / 10_000.0,
                    if open.notes.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", open.notes.join(", "))
                    }
                ),
                Err(e) => err_label(&e),
            };
            out.push(format!("Initialize exclusive {}: {text}", a.describe()));
        }
    }
    out.push("=== einde apparaatrapport ===".into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_without_sweep_or_ladder_is_polling_only() {
        let fmts = standard_specs(None);
        let opts = NovaOptions {
            excl_polling: true,
            ..Default::default()
        };
        let plan = plan_attempts(&fmts, 30_000, 100_000, &opts);
        assert!(plan.iter().all(|a| a.polling));
        assert_eq!(plan.len(), MAX_INIT_FORMATS);
    }

    #[test]
    fn plan_is_bounded() {
        let fmts = sweep_formats(None);
        let opts = NovaOptions {
            excl_sweep: true,
            excl_period_ladder: true,
            excl_polling: true,
            ..Default::default()
        };
        let plan = plan_attempts(&fmts, 30_000, 100_000, &opts);
        assert_eq!(plan.len(), MAX_INIT_ATTEMPTS);
        // First format: the whole ladder event-driven, then no category,
        // then polling at min and default.
        assert_eq!(plan[0].period_hns, 30_000);
        assert!(!plan[0].polling && plan[0].category);
        assert!(plan[..10].iter().any(|a| !a.category));
        assert!(plan[..10]
            .iter()
            .any(|a| a.polling && a.period_hns == 100_000));
    }
}
