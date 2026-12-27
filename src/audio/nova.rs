//! Platform-independent pieces of the Arctis Nova 5 experiments (night run
//! N3, spec-nightly.md D17). The Windows side lives in `nova_win.rs`; this
//! file holds everything that can be unit tested on any OS:
//!
//! * [`NovaOptions`]: the N3 experiment toggles as the WASAPI code sees them;
//! * [`FormatSpec`] + [`sweep_formats`]: the exhaustive exclusive-mode format
//!   list (rate x channels x sample type x WAVEFORMAT tag x channel mask);
//! * [`period_ladder_hns`]: exclusive periods to try after the minimum fails;
//! * [`hresult_name`]: readable names for the WASAPI error codes in the log;
//! * [`is_virtual_endpoint`] / [`pick_real_endpoint`]: avoid SteelSeries
//!   Sonar (and other virtual) endpoints;
//! * [`late_write_delay_hns`]: the "write just before the engine pass" delay.
//!
//! Background (sources in the N3 report): the Nova 5 dongle enumerates as a
//! USB Audio Class 1.0 device (interface class 01-01-00, i.e. protocol 0 =
//! UAC1), so Windows drives it with `usbaudio.sys`, an AVStream driver that
//! does not declare small WaveRT packet sizes. IAudioClient3 then offers
//! only the default 10 ms shared period; only exclusive mode can go lower.

use super::convert::SampleFormat;
use super::exclusive::{channel_mask, FormatCandidate, EXCLUSIVE_CANDIDATES};

/// The N3 experiment toggles relevant to opening devices. All off = the
/// default behaviour, byte for byte.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NovaOptions {
    /// Log a full capability report of the endpoint before opening it.
    pub diagnose: bool,
    /// After the standard exclusive attempt fails: try every format variant
    /// (incl. other sample rates with our own resampling) and no category.
    pub excl_sweep: bool,
    /// After the minimum period fails: try larger exclusive periods.
    pub excl_period_ladder: bool,
    /// After event-driven exclusive fails: timer-driven (push) exclusive.
    pub excl_polling: bool,
    /// Shared mode: pick the format with the smallest engine period.
    pub shared_format_sweep: bool,
    /// Shared mode: AUDCLNT_STREAMOPTIONS_RAW (bypass APOs) when supported.
    pub shared_raw: bool,
    /// Shared mode render: write just before the engine's next pass.
    pub shared_late_write: bool,
    /// Prefer the real headset endpoint over a Sonar/virtual one.
    pub avoid_virtual: bool,
}

impl NovaOptions {
    pub fn from_experiments(e: &crate::experiments::Experiments) -> Self {
        NovaOptions {
            diagnose: e.nova_diagnose,
            excl_sweep: e.nova_excl_sweep,
            excl_period_ladder: e.nova_excl_period_ladder,
            excl_polling: e.nova_excl_polling,
            shared_format_sweep: e.nova_shared_format_sweep,
            shared_raw: e.nova_shared_raw,
            shared_late_write: e.nova_shared_late_write,
            avoid_virtual: e.nova_avoid_virtual,
        }
    }

    /// Any exclusive fallback variant on (the standard attempt runs first).
    pub fn any_exclusive_fallback(&self) -> bool {
        self.excl_sweep || self.excl_period_ladder || self.excl_polling
    }
}

/// `wFormatTag` flavour of a probed format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaveTag {
    /// `WAVE_FORMAT_EXTENSIBLE` (what the standard path always uses).
    Extensible,
    /// Plain `WAVEFORMATEX` with `WAVE_FORMAT_PCM` / `WAVE_FORMAT_IEEE_FLOAT`.
    /// Some (older/USB) drivers only match exclusive formats in this form.
    Plain,
}

/// One exclusive-mode format to probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatSpec {
    pub rate: u32,
    pub cand: FormatCandidate,
    pub tag: WaveTag,
    /// `dwChannelMask` (ignored for [`WaveTag::Plain`]).
    pub mask: u32,
}

impl FormatSpec {
    /// The standard path's format: EXTENSIBLE with the default channel mask.
    pub const fn standard(rate: u32, cand: FormatCandidate) -> Self {
        FormatSpec {
            rate,
            cand,
            tag: WaveTag::Extensible,
            mask: channel_mask(cand.channels),
        }
    }

    /// Short description for the log, e.g. `48000/2ch/i16 EXT 0x3`.
    pub fn describe(&self) -> String {
        let sample = match (self.cand.sample, self.cand.valid_bits) {
            (SampleFormat::I16, _) => "i16".to_string(),
            (SampleFormat::I24, _) => "i24".to_string(),
            (SampleFormat::I32, 32) => "i32".to_string(),
            (SampleFormat::I32, v) => format!("i{v}in32"),
            (SampleFormat::F32, _) => "f32".to_string(),
        };
        let tag = match self.tag {
            WaveTag::Extensible => format!("EXT 0x{:x}", self.mask),
            WaveTag::Plain if self.cand.is_float() => "IEEE_FLOAT".to_string(),
            WaveTag::Plain => "PCM".to_string(),
        };
        format!("{}/{}ch/{} {}", self.rate, self.cand.channels, sample, tag)
    }
}

/// Sample rates of the sweep, in order of preference. 48 kHz needs no
/// conversion; the others are resampled to/from 48 kHz by
/// [`super::resample::Resampler`] on the audio thread.
pub const SWEEP_RATES: [u32; 5] = [48_000, 96_000, 44_100, 32_000, 16_000];

/// Alternative channel masks to try after the standard one (some drivers
/// want 0 = "unspecified", a mono USB terminal may be described as front
/// left instead of front centre).
fn alt_masks(channels: u16) -> &'static [u32] {
    match channels {
        1 => &[0x1, 0],
        2 => &[0],
        _ => &[],
    }
}

/// Every format the exhaustive exclusive sweep probes, in order of
/// preference: the device's native format (if known) first, then for each
/// rate in [`SWEEP_RATES`] the [`EXCLUSIVE_CANDIDATES`] in their usual order,
/// each as EXTENSIBLE with the standard mask, then the alternative masks,
/// then (where legal) plain `WAVEFORMATEX`. No duplicates.
pub fn sweep_formats(native: Option<(u32, FormatCandidate)>) -> Vec<FormatSpec> {
    let mut out: Vec<FormatSpec> = Vec::new();
    let add = |f: FormatSpec, out: &mut Vec<FormatSpec>| {
        if !out.contains(&f) {
            out.push(f);
        }
    };
    let variants = |rate: u32, c: FormatCandidate, out: &mut Vec<FormatSpec>| {
        add(FormatSpec::standard(rate, c), out);
        for &mask in alt_masks(c.channels) {
            add(
                FormatSpec {
                    rate,
                    cand: c,
                    tag: WaveTag::Extensible,
                    mask,
                },
                out,
            );
        }
        // Plain WAVEFORMATEX cannot express "24 valid bits in 32".
        if c.valid_bits == c.container_bits() && c.channels <= 2 {
            add(
                FormatSpec {
                    rate,
                    cand: c,
                    tag: WaveTag::Plain,
                    mask: 0,
                },
                out,
            );
        }
    };
    if let Some((rate, c)) = native {
        if SWEEP_RATES.contains(&rate) && c.channels <= 2 {
            variants(rate, c, &mut out);
        }
    }
    for rate in SWEEP_RATES {
        for c in EXCLUSIVE_CANDIDATES {
            variants(rate, c, &mut out);
        }
    }
    out
}

/// Exclusive periods (100 ns units) to try, in order, for the period ladder:
/// the minimum, then 4, 5, 6, 8 and 10 ms, then the default period, keeping
/// only values within [`min_hns`, max(default, 10 ms)] and without duplicates.
/// Without the ladder only the minimum is tried.
pub fn period_ladder_hns(min_hns: i64, default_hns: i64, ladder: bool) -> Vec<i64> {
    let min_hns = min_hns.max(1);
    let mut out = vec![min_hns];
    if !ladder {
        return out;
    }
    let cap = default_hns.max(100_000);
    for ms in [4i64, 5, 6, 8, 10] {
        let hns = ms * 10_000;
        if hns > min_hns && hns <= cap && !out.contains(&hns) {
            out.push(hns);
        }
    }
    if default_hns > min_hns && !out.contains(&default_hns) {
        out.push(default_hns);
    }
    out
}

/// Readable name of an HRESULT for the logs (WASAPI + common COM codes).
pub fn hresult_name(code: u32) -> &'static str {
    match code {
        0x0000_0000 => "S_OK",
        0x0000_0001 => "S_FALSE",
        0x8889_0001 => "AUDCLNT_E_NOT_INITIALIZED",
        0x8889_0002 => "AUDCLNT_E_ALREADY_INITIALIZED",
        0x8889_0003 => "AUDCLNT_E_WRONG_ENDPOINT_TYPE",
        0x8889_0004 => "AUDCLNT_E_DEVICE_INVALIDATED",
        0x8889_0005 => "AUDCLNT_E_NOT_STOPPED",
        0x8889_0006 => "AUDCLNT_E_BUFFER_TOO_LARGE",
        0x8889_0007 => "AUDCLNT_E_OUT_OF_ORDER",
        0x8889_0008 => "AUDCLNT_E_UNSUPPORTED_FORMAT",
        0x8889_0009 => "AUDCLNT_E_INVALID_SIZE",
        0x8889_000A => "AUDCLNT_E_DEVICE_IN_USE",
        0x8889_000B => "AUDCLNT_E_BUFFER_OPERATION_PENDING",
        0x8889_000C => "AUDCLNT_E_THREAD_NOT_REGISTERED",
        0x8889_000E => "AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED",
        0x8889_000F => "AUDCLNT_E_ENDPOINT_CREATE_FAILED",
        0x8889_0010 => "AUDCLNT_E_SERVICE_NOT_RUNNING",
        0x8889_0011 => "AUDCLNT_E_EVENTHANDLE_NOT_EXPECTED",
        0x8889_0012 => "AUDCLNT_E_EXCLUSIVE_MODE_ONLY",
        0x8889_0013 => "AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL",
        0x8889_0014 => "AUDCLNT_E_EVENTHANDLE_NOT_SET",
        0x8889_0015 => "AUDCLNT_E_INCORRECT_BUFFER_SIZE",
        0x8889_0016 => "AUDCLNT_E_BUFFER_SIZE_ERROR",
        0x8889_0017 => "AUDCLNT_E_CPUUSAGE_EXCEEDED",
        0x8889_0018 => "AUDCLNT_E_BUFFER_ERROR",
        0x8889_0019 => "AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED",
        0x8889_0020 => "AUDCLNT_E_INVALID_DEVICE_PERIOD",
        0x8889_0021 => "AUDCLNT_E_INVALID_STREAM_FLAG",
        0x8889_0022 => "AUDCLNT_E_ENDPOINT_OFFLOAD_NOT_CAPABLE",
        0x8889_0023 => "AUDCLNT_E_OUT_OF_OFFLOAD_RESOURCES",
        0x8889_0024 => "AUDCLNT_E_OFFLOAD_MODE_ONLY",
        0x8889_0025 => "AUDCLNT_E_NONOFFLOAD_MODE_ONLY",
        0x8889_0026 => "AUDCLNT_E_RESOURCES_INVALIDATED",
        0x8889_0027 => "AUDCLNT_E_RAW_MODE_UNSUPPORTED",
        0x8889_0028 => "AUDCLNT_E_ENGINE_PERIODICITY_LOCKED",
        0x8889_0029 => "AUDCLNT_E_ENGINE_FORMAT_LOCKED",
        0x8007_0057 => "E_INVALIDARG",
        0x8007_000E => "E_OUTOFMEMORY",
        0x8000_4002 => "E_NOINTERFACE",
        0x8000_4005 => "E_FAIL",
        0x8000_4001 => "E_NOTIMPL",
        0x8000_4003 => "E_POINTER",
        0x8007_0005 => "E_ACCESSDENIED",
        0x8007_0490 => "E_NOTFOUND",
        _ => "?",
    }
}

/// `NAME (0x88890008)` for an HRESULT code.
pub fn hresult_label(code: u32) -> String {
    format!("{} (0x{code:08X})", hresult_name(code))
}

/// Words that mark a virtual (software) audio endpoint: SteelSeries Sonar
/// creates "SteelSeries Sonar - Gaming/Chat/Media/Aux/Microphone" devices
/// per mixer channel; exclusive mode on those is not possible and Sonar adds
/// its own processing buffer.
const VIRTUAL_MARKERS: [&str; 6] = [
    "sonar",
    "virtual",
    "voicemeeter",
    "vb-audio",
    "cable input",
    "cable output",
];

/// True if an endpoint looks virtual, judged by its friendly name and its
/// adapter name (`PKEY_DeviceInterface_FriendlyName`), case-insensitively.
pub fn is_virtual_endpoint(name: &str, adapter: &str) -> bool {
    let text = format!("{name} {adapter}").to_lowercase();
    VIRTUAL_MARKERS.iter().any(|m| text.contains(m))
}

/// One endpoint as seen by [`pick_real_endpoint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointFacts {
    pub id: String,
    pub name: String,
    pub adapter: String,
}

/// Words that identify the real SteelSeries headset endpoint.
const HEADSET_MARKERS: [&str; 2] = ["arctis", "steelseries"];

/// When `current` is a virtual endpoint, the id of a real (non-virtual)
/// SteelSeries headset endpoint among `all` to open instead; `None` when
/// `current` is already real or no such endpoint exists. A single match is
/// required: with two real headsets we would only be guessing.
pub fn pick_real_endpoint(current: &EndpointFacts, all: &[EndpointFacts]) -> Option<String> {
    if !is_virtual_endpoint(&current.name, &current.adapter) {
        return None;
    }
    let mut real = all.iter().filter(|e| {
        let text = format!("{} {}", e.name, e.adapter).to_lowercase();
        e.id != current.id
            && !is_virtual_endpoint(&e.name, &e.adapter)
            && HEADSET_MARKERS.iter().any(|m| text.contains(m))
    });
    let first = real.next()?;
    if real.next().is_some() {
        return None;
    }
    Some(first.id.clone())
}

/// Safety margin kept before the shared-mode engine's next pass when
/// writing late (3 ms: engine processing time + thread wake-up jitter).
pub const LATE_WRITE_MARGIN_HNS: i64 = 30_000;

/// Delay (100 ns) between a shared-mode render event and our write, for the
/// `nova_shared_late_write` experiment.
///
/// Why it helps: in shared mode the engine reads one whole period from our
/// buffer per pass and signals our event right after that pass. Whatever we
/// write at the event then sits in the buffer for a full period until the
/// next pass. Writing `period - margin` later delivers audio that is that
/// much fresher, with the same jitter-buffer depth. 0 (= write at once, as
/// before) for periods under 5 ms, where the gain is below the risk.
pub fn late_write_delay_hns(period_frames: u32, rate: u32) -> i64 {
    if rate == 0 {
        return 0;
    }
    let period_hns = period_frames as i64 * 10_000_000 / rate as i64;
    if period_hns < 50_000 {
        return 0;
    }
    period_hns - LATE_WRITE_MARGIN_HNS
}

/// Frames at `from_rate` converted to frames at `to_rate`, rounded to the
/// nearest frame (period / buffer sizes reported at 48 kHz).
pub fn convert_frames(frames: u32, from_rate: u32, to_rate: u32) -> u32 {
    if from_rate == to_rate || from_rate == 0 {
        return frames;
    }
    ((frames as u64 * to_rate as u64 + from_rate as u64 / 2) / from_rate as u64) as u32
}

/// When an exclusive event-driven stream got a buffer much larger than the
/// requested period (seen on UAC1 USB devices, where WASAPI may allocate 8x
/// the period, per PortAudio's `pa_win_wasapi.c`), the factor to shrink the
/// request by; `None` when the buffer is within 2x of the request.
pub fn oversize_ratio(requested_frames: u32, got_frames: u32) -> Option<u32> {
    if requested_frames == 0 || got_frames < requested_frames * 2 {
        return None;
    }
    Some(got_frames / requested_frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_starts_with_native_then_standard_order() {
        let native = (48_000, FormatCandidate::new(2, SampleFormat::I24, 24));
        let list = sweep_formats(Some(native));
        assert_eq!(list[0], FormatSpec::standard(48_000, native.1));
        // Then the alternative mask and the plain form of the native format.
        assert_eq!(list[1].mask, 0);
        assert_eq!(list[2].tag, WaveTag::Plain);
        // The first standard candidate comes next.
        assert_eq!(
            list[3],
            FormatSpec::standard(48_000, EXCLUSIVE_CANDIDATES[0])
        );
        // No duplicates (the native format reappears in the candidate list).
        for (i, a) in list.iter().enumerate() {
            assert!(!list[i + 1..].contains(a), "duplicate {}", a.describe());
        }
    }

    #[test]
    fn sweep_covers_every_rate_candidate_and_tag() {
        let list = sweep_formats(None);
        for rate in SWEEP_RATES {
            for c in EXCLUSIVE_CANDIDATES {
                assert!(list.contains(&FormatSpec::standard(rate, c)));
                let plain = list
                    .iter()
                    .any(|f| f.rate == rate && f.cand == c && f.tag == WaveTag::Plain);
                assert_eq!(plain, c.valid_bits == c.container_bits(), "{c:?}");
            }
        }
        // 48 kHz entries all come before any other rate.
        let last48 = list.iter().rposition(|f| f.rate == 48_000).unwrap();
        assert!(list[..=last48].iter().all(|f| f.rate == 48_000));
        // Mono alternatives: front-left and unspecified.
        let mono16 = FormatCandidate::new(1, SampleFormat::I16, 16);
        let masks: Vec<u32> = list
            .iter()
            .filter(|f| f.rate == 48_000 && f.cand == mono16 && f.tag == WaveTag::Extensible)
            .map(|f| f.mask)
            .collect();
        assert_eq!(masks, vec![0x4, 0x1, 0]);
    }

    #[test]
    fn native_with_unknown_rate_is_skipped() {
        let odd = (22_050, FormatCandidate::new(2, SampleFormat::I16, 16));
        assert_eq!(sweep_formats(Some(odd)), sweep_formats(None));
    }

    #[test]
    fn describe_is_readable() {
        let f = FormatSpec::standard(48_000, FormatCandidate::new(2, SampleFormat::I32, 24));
        assert_eq!(f.describe(), "48000/2ch/i24in32 EXT 0x3");
        let p = FormatSpec {
            tag: WaveTag::Plain,
            mask: 0,
            ..FormatSpec::standard(44_100, FormatCandidate::new(1, SampleFormat::F32, 32))
        };
        assert_eq!(p.describe(), "44100/1ch/f32 IEEE_FLOAT");
    }

    #[test]
    fn ladder() {
        // 3 ms minimum, 10 ms default.
        assert_eq!(period_ladder_hns(30_000, 100_000, false), vec![30_000]);
        assert_eq!(
            period_ladder_hns(30_000, 100_000, true),
            vec![30_000, 40_000, 50_000, 60_000, 80_000, 100_000]
        );
        // Odd default is appended; values under the minimum are skipped.
        assert_eq!(
            period_ladder_hns(53_333, 106_667, true),
            vec![53_333, 60_000, 80_000, 100_000, 106_667]
        );
        // Minimum already 10 ms: nothing else to try.
        assert_eq!(period_ladder_hns(100_000, 100_000, true), vec![100_000]);
        // Garbage minimum does not produce a zero period.
        assert_eq!(period_ladder_hns(0, 0, false), vec![1]);
    }

    #[test]
    fn hresult_names() {
        assert_eq!(hresult_name(0x8889_0008), "AUDCLNT_E_UNSUPPORTED_FORMAT");
        assert_eq!(hresult_name(0x8889_000A), "AUDCLNT_E_DEVICE_IN_USE");
        assert_eq!(
            hresult_name(0x8889_000E),
            "AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED"
        );
        assert_eq!(hresult_name(0x8007_0057), "E_INVALIDARG");
        assert_eq!(hresult_name(0x1234_5678), "?");
        assert_eq!(
            hresult_label(0x8889_0019),
            "AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED (0x88890019)"
        );
    }

    fn ep(id: &str, name: &str, adapter: &str) -> EndpointFacts {
        EndpointFacts {
            id: id.into(),
            name: name.into(),
            adapter: adapter.into(),
        }
    }

    #[test]
    fn virtual_detection() {
        assert!(is_virtual_endpoint(
            "Chat",
            "SteelSeries Sonar Virtual Audio Device"
        ));
        assert!(is_virtual_endpoint("SteelSeries Sonar - Gaming", ""));
        assert!(is_virtual_endpoint("CABLE Input", "VB-Audio Virtual Cable"));
        assert!(!is_virtual_endpoint(
            "Hoofdtelefoon",
            "SteelSeries Arctis Nova 5"
        ));
        assert!(!is_virtual_endpoint("Luidsprekers", "Realtek(R) Audio"));
    }

    #[test]
    fn real_endpoint_is_picked_only_when_unambiguous() {
        let sonar = ep(
            "s",
            "SteelSeries Sonar - Chat",
            "SteelSeries Sonar Virtual Audio Device",
        );
        let nova = ep("n", "Hoofdtelefoon", "SteelSeries Arctis Nova 5");
        let realtek = ep("r", "Luidsprekers", "Realtek(R) Audio");
        let all = vec![sonar.clone(), nova.clone(), realtek.clone()];
        assert_eq!(pick_real_endpoint(&sonar, &all), Some("n".into()));
        // Already real: keep it.
        assert_eq!(pick_real_endpoint(&nova, &all), None);
        assert_eq!(pick_real_endpoint(&realtek, &all), None);
        // Two real headsets: do not guess.
        let pro = ep("p", "Chat", "SteelSeries Arctis Pro Wireless");
        let two = vec![sonar.clone(), nova, pro];
        assert_eq!(pick_real_endpoint(&sonar, &two), None);
        // None: nothing to switch to.
        assert_eq!(pick_real_endpoint(&sonar, &[sonar.clone(), realtek]), None);
    }

    #[test]
    fn late_write_delay() {
        // 10 ms period at 48 kHz: write 7 ms after the event.
        assert_eq!(late_write_delay_hns(480, 48_000), 70_000);
        // Small periods: no delay (unchanged behaviour).
        assert_eq!(late_write_delay_hns(144, 48_000), 0);
        assert_eq!(late_write_delay_hns(239, 48_000), 0);
        assert_eq!(late_write_delay_hns(240, 48_000), 20_000);
        assert_eq!(late_write_delay_hns(480, 0), 0);
    }

    #[test]
    fn frame_conversion() {
        assert_eq!(convert_frames(480, 48_000, 48_000), 480);
        assert_eq!(convert_frames(441, 44_100, 48_000), 480);
        assert_eq!(convert_frames(288, 96_000, 48_000), 144);
        assert_eq!(convert_frames(160, 16_000, 48_000), 480);
    }

    #[test]
    fn oversize() {
        assert_eq!(oversize_ratio(144, 144), None);
        assert_eq!(oversize_ratio(144, 287), None);
        assert_eq!(oversize_ratio(144, 1152), Some(8));
        assert_eq!(oversize_ratio(0, 1152), None);
    }

    #[test]
    fn options_follow_experiments() {
        let mut e = crate::experiments::Experiments::default();
        assert_eq!(NovaOptions::from_experiments(&e), NovaOptions::default());
        e.nova_excl_polling = true;
        let o = NovaOptions::from_experiments(&e);
        assert!(o.excl_polling && o.any_exclusive_fallback());
        e = Default::default();
        e.nova_shared_late_write = true;
        assert!(!NovaOptions::from_experiments(&e).any_exclusive_fallback());
    }
}
