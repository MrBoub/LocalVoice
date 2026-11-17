//! Conversion between the device's native format and the internal format
//! (mono i16 @ 48 kHz). Platform-independent so it can be unit tested anywhere.
//!
//! These functions run inside the realtime audio threads: they never allocate.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    /// 32-bit IEEE float, the usual Windows shared-mode mix format.
    F32,
    I16,
    /// 32-bit integer container (also used for 24-bit-in-32).
    I32,
    /// Packed 24-bit integer (3-byte container), the native format of many
    /// USB audio devices in exclusive mode.
    I24,
}

impl SampleFormat {
    pub const fn bytes(self) -> usize {
        match self {
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
            SampleFormat::F32 | SampleFormat::I32 => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample: SampleFormat,
}

impl DeviceFormat {
    /// Bytes per frame (one sample for every channel).
    pub const fn block_align(&self) -> usize {
        self.channels as usize * self.sample.bytes()
    }
}

#[inline]
fn f32_to_i16(x: f32) -> i16 {
    (x * 32767.0).round().clamp(-32768.0, 32767.0) as i16
}

#[inline]
fn read_sample(bytes: &[u8], fmt: SampleFormat) -> i32 {
    // Returns the sample scaled to i16 range but kept in i32 for summing.
    match fmt {
        SampleFormat::I16 => i16::from_le_bytes([bytes[0], bytes[1]]) as i32,
        SampleFormat::I32 => i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) >> 16,
        SampleFormat::I24 => i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 16,
        SampleFormat::F32 => {
            f32_to_i16(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])) as i32
        }
    }
}

/// Downmixes interleaved device audio to mono i16 by averaging the channels.
/// Converts `min(frames in src, out.len())` frames and returns that count.
pub fn device_to_mono(src: &[u8], fmt: &DeviceFormat, out: &mut [i16]) -> usize {
    let ch = fmt.channels.max(1) as usize;
    let sb = fmt.sample.bytes();
    let frames = (src.len() / fmt.block_align()).min(out.len());
    for (i, o) in out.iter_mut().take(frames).enumerate() {
        let frame = &src[i * ch * sb..(i + 1) * ch * sb];
        let sum: i32 = frame
            .chunks_exact(sb)
            .map(|s| read_sample(s, fmt.sample))
            .sum();
        *o = (sum / ch as i32) as i16;
    }
    frames
}

/// Writes mono i16 audio to every channel of an interleaved device buffer.
/// Converts `min(src.len(), frames that fit in dst)` frames and returns that count.
pub fn mono_to_device(src: &[i16], fmt: &DeviceFormat, dst: &mut [u8]) -> usize {
    let ch = fmt.channels.max(1) as usize;
    let sb = fmt.sample.bytes();
    let frames = (dst.len() / fmt.block_align()).min(src.len());
    for (i, &s) in src.iter().take(frames).enumerate() {
        let frame = &mut dst[i * ch * sb..(i + 1) * ch * sb];
        for out in frame.chunks_exact_mut(sb) {
            match fmt.sample {
                SampleFormat::I16 => out.copy_from_slice(&s.to_le_bytes()),
                SampleFormat::I32 => out.copy_from_slice(&((s as i32) << 16).to_le_bytes()),
                SampleFormat::I24 => out.copy_from_slice(&((s as i32) << 8).to_le_bytes()[..3]),
                SampleFormat::F32 => out.copy_from_slice(&(s as f32 / 32768.0).to_le_bytes()),
            }
        }
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEREO_F32: DeviceFormat = DeviceFormat {
        sample_rate: 48_000,
        channels: 2,
        sample: SampleFormat::F32,
    };

    fn f32_bytes(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn stereo_float_downmix_averages() {
        let src = f32_bytes(&[0.5, 0.5, 1.0, 0.0, -1.0, -1.0]);
        let mut out = [0i16; 3];
        assert_eq!(device_to_mono(&src, &STEREO_F32, &mut out), 3);
        assert_eq!(out, [16384, 16383, -32767]);
    }

    #[test]
    fn float_clips_instead_of_wrapping() {
        let src = f32_bytes(&[2.0, 2.0]);
        let mut out = [0i16; 1];
        device_to_mono(&src, &STEREO_F32, &mut out);
        assert_eq!(out[0], 32767);
    }

    #[test]
    fn i32_and_i16_inputs() {
        let fmt32 = DeviceFormat {
            sample_rate: 48_000,
            channels: 1,
            sample: SampleFormat::I32,
        };
        let src: Vec<u8> = (1000i32 << 16).to_le_bytes().to_vec();
        let mut out = [0i16; 1];
        device_to_mono(&src, &fmt32, &mut out);
        assert_eq!(out[0], 1000);

        let fmt16 = DeviceFormat {
            sample_rate: 48_000,
            channels: 2,
            sample: SampleFormat::I16,
        };
        let src: Vec<u8> = [100i16, 300].iter().flat_map(|x| x.to_le_bytes()).collect();
        device_to_mono(&src, &fmt16, &mut out);
        assert_eq!(out[0], 200);
    }

    #[test]
    fn packed_24_bit_roundtrip() {
        let fmt24 = DeviceFormat {
            sample_rate: 48_000,
            channels: 2,
            sample: SampleFormat::I24,
        };
        assert_eq!(fmt24.block_align(), 6);
        let input = [0i16, 1234, -32768, 32767, -1];
        let mut dev = vec![0u8; input.len() * fmt24.block_align()];
        assert_eq!(mono_to_device(&input, &fmt24, &mut dev), input.len());
        // 1234 << 8 = 0x04d200, little endian, on both channels.
        assert_eq!(&dev[6..12], &[0x00, 0xd2, 0x04, 0x00, 0xd2, 0x04]);
        let mut back = [0i16; 5];
        device_to_mono(&dev, &fmt24, &mut back);
        assert_eq!(back, input);
        // A 24-bit device sample keeps its top 16 bits.
        let src = [0x56, 0x34, 0x12];
        let mono24 = DeviceFormat {
            channels: 1,
            ..fmt24
        };
        let mut out = [0i16; 1];
        device_to_mono(&src, &mono24, &mut out);
        assert_eq!(out[0], 0x1234);
    }

    #[test]
    fn output_limited_by_smaller_buffer() {
        let src = f32_bytes(&[0.0; 8]); // 4 stereo frames
        let mut out = [1i16; 2];
        assert_eq!(device_to_mono(&src, &STEREO_F32, &mut out), 2);
    }

    #[test]
    fn mono_roundtrip_through_stereo_float() {
        let input = [0i16, 1234, -32768, 32767, -1];
        let mut dev = vec![0u8; input.len() * STEREO_F32.block_align()];
        assert_eq!(mono_to_device(&input, &STEREO_F32, &mut dev), input.len());
        let mut back = [0i16; 5];
        device_to_mono(&dev, &STEREO_F32, &mut back);
        for (a, b) in input.iter().zip(back.iter()) {
            assert!((*a as i32 - *b as i32).abs() <= 1, "{a} vs {b}");
        }
    }
}
