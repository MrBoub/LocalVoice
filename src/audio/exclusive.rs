//! Platform-independent pieces of the "Lage-latency modus" (exclusive mode,
//! spec D4 / M8), split out of `wasapi.rs` so they can be unit tested anywhere.
//!
//! * [`ShareMode`]: which WASAPI share mode an endpoint is opened in.
//! * [`EXCLUSIVE_CANDIDATES`]: the formats tried, in order, with
//!   `IAudioClient::IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, ..)`.
//! * [`aligned_period_hns`]: the buffer-duration formula Microsoft prescribes
//!   after `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`.
//! * [`ExclusiveUnavailable`]: why exclusive mode could not be used, so the
//!   caller can fall back to shared mode and show a tray notice.

use super::convert::SampleFormat;

/// WASAPI share mode for an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShareMode {
    /// Shared mode through the Windows audio engine (default; Discord can
    /// keep using the mic at the same time).
    #[default]
    Shared,
    /// Exclusive mode: we own the device, no engine mixing, smallest period.
    Exclusive,
}

/// One exclusive-mode format to try (always 48 kHz, see `INTERNAL_RATE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatCandidate {
    pub channels: u16,
    pub sample: SampleFormat,
    /// `WAVEFORMATEXTENSIBLE::Samples.wValidBitsPerSample`. 24 with an
    /// [`SampleFormat::I32`] container is the common "24-in-32" layout; our
    /// converter reads the top 16 bits so it handles that unchanged.
    pub valid_bits: u16,
}

impl FormatCandidate {
    pub const fn new(channels: u16, sample: SampleFormat, valid_bits: u16) -> Self {
        FormatCandidate {
            channels,
            sample,
            valid_bits,
        }
    }

    /// Container size in bits (`wBitsPerSample`).
    pub const fn container_bits(&self) -> u16 {
        (self.sample.bytes() * 8) as u16
    }

    /// Whether the subformat is IEEE float (else integer PCM).
    pub const fn is_float(&self) -> bool {
        matches!(self.sample, SampleFormat::F32)
    }
}

/// Exclusive-mode formats in order of preference: the smallest format first
/// (spec "Lage-latency modus: exclusive mode met het kleinste ondersteunde
/// formaat"). Mono before stereo (headset mics are often mono; render devices
/// are usually stereo-only and will skip the mono entries), then i16, packed
/// 24-bit (3-byte container, common on USB devices), i32 (32 and 24 valid
/// bits), f32. All are 48 kHz. The device's own native format (from
/// `PKEY_AudioEngine_DeviceFormat`) is tried before these when it is 48 kHz.
pub const EXCLUSIVE_CANDIDATES: [FormatCandidate; 10] = [
    FormatCandidate::new(1, SampleFormat::I16, 16),
    FormatCandidate::new(1, SampleFormat::I24, 24),
    FormatCandidate::new(1, SampleFormat::I32, 32),
    FormatCandidate::new(1, SampleFormat::I32, 24),
    FormatCandidate::new(1, SampleFormat::F32, 32),
    FormatCandidate::new(2, SampleFormat::I16, 16),
    FormatCandidate::new(2, SampleFormat::I24, 24),
    FormatCandidate::new(2, SampleFormat::I32, 32),
    FormatCandidate::new(2, SampleFormat::I32, 24),
    FormatCandidate::new(2, SampleFormat::F32, 32),
];

/// `WAVEFORMATEXTENSIBLE::dwChannelMask` for a channel count. Some drivers
/// reject a zero mask in exclusive mode, so name the speakers explicitly.
pub const fn channel_mask(channels: u16) -> u32 {
    const SPEAKER_FRONT_LEFT: u32 = 0x1;
    const SPEAKER_FRONT_RIGHT: u32 = 0x2;
    const SPEAKER_FRONT_CENTER: u32 = 0x4;
    match channels {
        1 => SPEAKER_FRONT_CENTER,
        2 => SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
        _ => 0,
    }
}

/// Buffer duration (REFERENCE_TIME, 100 ns units) for `frames` at `rate`,
/// exactly as in the `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` recipe of
/// <https://learn.microsoft.com/windows/win32/api/audioclient/nf-audioclient-iaudioclient-initialize>:
/// `(REFERENCE_TIME)((10000.0 * 1000 / nSamplesPerSec * nFrames) + 0.5)`.
pub fn aligned_period_hns(frames: u32, rate: u32) -> i64 {
    (10_000.0 * 1000.0 / rate as f64 * frames as f64 + 0.5) as i64
}

/// REFERENCE_TIME (100 ns) to frames at `rate`, rounded to nearest.
pub fn hns_to_frames(hns: i64, rate: u32) -> u32 {
    ((hns as f64 * rate as f64 / 10_000_000.0) + 0.5) as u32
}

/// Why exclusive mode could not be used. The caller falls back to shared
/// mode and shows [`ExclusiveUnavailable::notice`] in the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusiveUnavailable {
    /// `AUDCLNT_E_DEVICE_IN_USE`: another app (typically Discord) has the
    /// device open, in shared or exclusive mode.
    DeviceInUse,
    /// `AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED`: the user unticked "Allow
    /// applications to take exclusive control of this device".
    NotAllowed,
    /// None of [`EXCLUSIVE_CANDIDATES`] is supported (or the driver rejected
    /// the format / period during `Initialize`).
    UnsupportedFormat,
}

impl ExclusiveUnavailable {
    /// Tray notice (Dutch, like the rest of the UI).
    pub const fn notice(self) -> &'static str {
        match self {
            ExclusiveUnavailable::DeviceInUse => {
                "Lage-latency modus niet beschikbaar: een andere app (bijv. Discord) gebruikt het \
                 apparaat. LocalVoice gebruikt de gedeelde modus."
            }
            ExclusiveUnavailable::NotAllowed => {
                "Lage-latency modus niet toegestaan: zet \"Toepassingen toestaan exclusieve \
                 controle over dit apparaat te nemen\" aan in de geluidsinstellingen. LocalVoice \
                 gebruikt de gedeelde modus."
            }
            ExclusiveUnavailable::UnsupportedFormat => {
                "Lage-latency modus niet ondersteund door dit apparaat. LocalVoice gebruikt de \
                 gedeelde modus."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_are_smallest_first_mono_before_stereo() {
        let c = &EXCLUSIVE_CANDIDATES;
        assert_eq!(c[0], FormatCandidate::new(1, SampleFormat::I16, 16));
        // All mono entries precede all stereo entries.
        let first_stereo = c.iter().position(|f| f.channels == 2).unwrap();
        assert!(c[..first_stereo].iter().all(|f| f.channels == 1));
        assert!(c[first_stereo..].iter().all(|f| f.channels == 2));
        // Within a channel count: i16, i24 packed, i32/32, i32/24, f32.
        for half in [&c[..first_stereo], &c[first_stereo..]] {
            let order: Vec<_> = half.iter().map(|f| (f.sample, f.valid_bits)).collect();
            assert_eq!(
                order,
                vec![
                    (SampleFormat::I16, 16),
                    (SampleFormat::I24, 24),
                    (SampleFormat::I32, 32),
                    (SampleFormat::I32, 24),
                    (SampleFormat::F32, 32),
                ]
            );
        }
        for f in c {
            assert!(f.valid_bits <= f.container_bits());
            assert_eq!(f.is_float(), f.sample == SampleFormat::F32);
        }
    }

    #[test]
    fn channel_masks() {
        assert_eq!(channel_mask(1), 0x4);
        assert_eq!(channel_mask(2), 0x3);
        assert_eq!(channel_mask(6), 0);
    }

    #[test]
    fn aligned_period_matches_ms_formula() {
        // 480 frames @ 48 kHz = 10 ms = 100_000 hns.
        assert_eq!(aligned_period_hns(480, 48_000), 100_000);
        // 128 frames @ 48 kHz = 2.6667 ms -> 26_667 hns (rounded).
        assert_eq!(aligned_period_hns(128, 48_000), 26_667);
        // 144 frames (a typical aligned size) = 3 ms.
        assert_eq!(aligned_period_hns(144, 48_000), 30_000);
    }

    #[test]
    fn hns_frames_round_trip() {
        for frames in [64u32, 128, 144, 160, 441, 480, 512] {
            let hns = aligned_period_hns(frames, 48_000);
            assert_eq!(hns_to_frames(hns, 48_000), frames);
        }
        // Typical minimum exclusive period 3 ms -> 144 frames.
        assert_eq!(hns_to_frames(30_000, 48_000), 144);
    }

    #[test]
    fn notices_are_distinct() {
        let all = [
            ExclusiveUnavailable::DeviceInUse,
            ExclusiveUnavailable::NotAllowed,
            ExclusiveUnavailable::UnsupportedFormat,
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(a.notice().contains("gedeelde modus"));
            for b in &all[i + 1..] {
                assert_ne!(a.notice(), b.notice());
            }
        }
    }
}
