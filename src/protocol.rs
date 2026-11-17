//! Wire format shared by every LocalVoice packet (see spec: "Pakketformaat").
//!
//! ```text
//! | ver u8 | type u8 | counter u64 LE | payload ... |
//! ```
//! For encrypted packets the payload is ciphertext + 16-byte Poly1305 tag
//! and `counter` doubles as the AEAD nonce (added in M4).

/// UDP port used for discovery, control and audio.
pub const PORT: u16 = 47820;
/// Bumped on any incompatible wire change; peers with another version are ignored.
pub const PROTOCOL_VERSION: u8 = 1;

/// Audio format on the wire: 48 kHz, 16-bit signed, mono.
pub const SAMPLE_RATE: u32 = 48_000;
/// One frame = 5 ms of audio.
pub const FRAME_MS: u32 = 5;
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE * FRAME_MS / 1000) as usize;
pub const FRAME_BYTES: usize = FRAME_SAMPLES * 2;

pub const HEADER_LEN: usize = 1 + 1 + 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    Discovery = 0x01,
    Handshake = 0x02,
    Audio = 0x03,
    Control = 0x04,
}

impl TryFrom<u8> for PacketType {
    type Error = ParseError;
    fn try_from(v: u8) -> Result<Self, ParseError> {
        match v {
            0x01 => Ok(Self::Discovery),
            0x02 => Ok(Self::Handshake),
            0x03 => Ok(Self::Audio),
            0x04 => Ok(Self::Control),
            other => Err(ParseError::UnknownType(other)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: PacketType,
    pub counter: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    TooShort,
    WrongVersion(u8),
    UnknownType(u8),
}

impl Header {
    /// Splits a received datagram into header and payload. Never allocates.
    pub fn parse(buf: &[u8]) -> Result<(Header, &[u8]), ParseError> {
        if buf.len() < HEADER_LEN {
            return Err(ParseError::TooShort);
        }
        if buf[0] != PROTOCOL_VERSION {
            return Err(ParseError::WrongVersion(buf[0]));
        }
        let kind = PacketType::try_from(buf[1])?;
        let counter = u64::from_le_bytes(buf[2..10].try_into().expect("slice is 8 bytes"));
        Ok((Header { kind, counter }, &buf[HEADER_LEN..]))
    }

    /// Writes the header into the start of `out`; returns bytes written.
    /// Panics if `out` is shorter than [`HEADER_LEN`] (a programming error).
    pub fn write(&self, out: &mut [u8]) -> usize {
        out[0] = PROTOCOL_VERSION;
        out[1] = self.kind as u8;
        out[2..10].copy_from_slice(&self.counter.to_le_bytes());
        HEADER_LEN
    }
}

/// One 5 ms frame of mono audio.
pub type Frame = [i16; FRAME_SAMPLES];

/// Audio payload: `capture_period u16 LE | FRAME_SAMPLES x i16 LE`.
/// The sender's device capture period (in samples) lets the receiver show an
/// end-to-end latency estimate; it is not needed for playout itself.
pub const AUDIO_PAYLOAD_LEN: usize = 2 + FRAME_BYTES;
pub const AUDIO_PACKET_LEN: usize = HEADER_LEN + AUDIO_PAYLOAD_LEN;

/// Serialises an audio packet into `out`. Never allocates.
pub fn encode_audio(
    seq: u64,
    capture_period: u16,
    frame: &Frame,
    out: &mut [u8; AUDIO_PACKET_LEN],
) {
    let n = Header {
        kind: PacketType::Audio,
        counter: seq,
    }
    .write(out);
    out[n..n + 2].copy_from_slice(&capture_period.to_le_bytes());
    for (dst, s) in out[n + 2..].chunks_exact_mut(2).zip(frame.iter()) {
        dst.copy_from_slice(&s.to_le_bytes());
    }
}

/// Parses an audio payload (after [`Header::parse`]). Returns the sender's
/// capture period, or `None` if the payload has the wrong size.
pub fn decode_audio(payload: &[u8], frame: &mut Frame) -> Option<u16> {
    if payload.len() != AUDIO_PAYLOAD_LEN {
        return None;
    }
    let period = u16::from_le_bytes([payload[0], payload[1]]);
    for (s, src) in frame.iter_mut().zip(payload[2..].chunks_exact(2)) {
        *s = i16::from_le_bytes([src[0], src[1]]);
    }
    Some(period)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_is_5ms_at_48k() {
        assert_eq!(FRAME_SAMPLES, 240);
        assert_eq!(FRAME_BYTES, 480);
    }

    #[test]
    fn roundtrip() {
        let h = Header {
            kind: PacketType::Audio,
            counter: 0x0102_0304_0506_0708,
        };
        let mut buf = [0u8; HEADER_LEN + 3];
        let n = h.write(&mut buf);
        buf[n..].copy_from_slice(&[7, 8, 9]);
        let (parsed, payload) = Header::parse(&buf).unwrap();
        assert_eq!(parsed, h);
        assert_eq!(payload, &[7, 8, 9]);
    }

    #[test]
    fn audio_roundtrip() {
        let mut frame = [0i16; FRAME_SAMPLES];
        for (i, s) in frame.iter_mut().enumerate() {
            *s = (i as i16).wrapping_mul(137);
        }
        let mut buf = [0u8; AUDIO_PACKET_LEN];
        encode_audio(42, 480, &frame, &mut buf);
        let (h, payload) = Header::parse(&buf).unwrap();
        assert_eq!(
            h,
            Header {
                kind: PacketType::Audio,
                counter: 42
            }
        );
        let mut back = [0i16; FRAME_SAMPLES];
        assert_eq!(decode_audio(payload, &mut back), Some(480));
        assert_eq!(back, frame);
        assert_eq!(decode_audio(&payload[1..], &mut back), None);
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(Header::parse(&[1, 3]), Err(ParseError::TooShort));
        let mut buf = [0u8; HEADER_LEN];
        Header {
            kind: PacketType::Control,
            counter: 1,
        }
        .write(&mut buf);
        buf[0] = 99;
        assert_eq!(Header::parse(&buf), Err(ParseError::WrongVersion(99)));
        buf[0] = PROTOCOL_VERSION;
        buf[1] = 0x7f;
        assert_eq!(Header::parse(&buf), Err(ParseError::UnknownType(0x7f)));
    }
}
