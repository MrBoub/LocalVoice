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
/// 2: audio frames of 1 ms instead of 5 ms.
pub const PROTOCOL_VERSION: u8 = 2;

/// Audio format on the wire: 48 kHz, 16-bit signed, mono.
pub const SAMPLE_RATE: u32 = 48_000;
/// One frame = 1 ms of audio. Common device periods are whole milliseconds
/// (3 ms = 144 samples exclusive, 10 ms shared), so a capture period always
/// ends exactly on a frame boundary and is sent at once: with 5 ms frames a
/// 3 ms device waited 0-2 ms extra for its frame to fill, and its packets
/// arrived in an irregular 3/6 ms rhythm. 1000 packets/s are ~1.4 Mbit/s
/// per direction including headers: nothing on a wired LAN.
pub const FRAME_MS: u32 = 1;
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

/// One frame (1 ms) of mono audio.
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

// ---------------------------------------------------------------------------
// Discovery beacon (type 0x01, plaintext)
// ---------------------------------------------------------------------------

/// Number of bytes in an identity [`Fingerprint`].
pub const FINGERPRINT_LEN: usize = 8;

/// Short identifier of an installation's static public key.
///
/// It is only a *hint* used to recognise the paired PC in discovery
/// beacons: anyone can put any fingerprint in a beacon. Real authentication
/// happens in the Noise handshake, which proves possession of the full key.
/// The crypto module derives it from the static public key (e.g. the first
/// 8 bytes of a hash of it).
///
/// `Ord` is used for the deterministic "who starts the handshake" tie-break.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Fingerprint(pub [u8; FINGERPRINT_LEN]);

impl std::fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// Identifies a LocalVoice beacon among other broadcast traffic on the port.
pub const BEACON_MAGIC: [u8; 4] = *b"LVOX";
/// Beacon flag bit 0: the sender has its "Koppelen…" (pairing) window open.
const FLAG_PAIRING_OPEN: u8 = 0x01;

/// Beacon payload:
/// `magic "LVOX" | version u8 | fingerprint 8 B | flags u8 | port u16 LE`.
pub const BEACON_PAYLOAD_LEN: usize = 4 + 1 + FINGERPRINT_LEN + 1 + 2;
pub const BEACON_PACKET_LEN: usize = HEADER_LEN + BEACON_PAYLOAD_LEN;

/// Contents of a discovery broadcast. Deliberately tiny: no PC names or
/// user names ever go over the wire in plaintext (spec: "Netwerk").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Beacon {
    /// Fingerprint of the sender's static public key.
    pub fingerprint: Fingerprint,
    /// The sender is in pairing mode and accepts a pairing handshake.
    pub pairing_open: bool,
    /// UDP port the sender receives audio/control on (normally [`PORT`]).
    pub port: u16,
}

/// Why a datagram is not a valid beacon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeaconError {
    /// The common header itself is malformed.
    Header(ParseError),
    /// A valid packet, but not of type [`PacketType::Discovery`].
    NotDiscovery(PacketType),
    /// The payload has the wrong size (contains the actual size).
    BadLength(usize),
    /// The payload does not start with [`BEACON_MAGIC`].
    BadMagic,
    /// The beacon was made by an incompatible protocol version.
    WrongVersion(u8),
    /// Port 0 cannot be sent to.
    BadPort,
}

impl From<ParseError> for BeaconError {
    fn from(e: ParseError) -> Self {
        BeaconError::Header(e)
    }
}

impl Beacon {
    /// Serialises a complete beacon datagram into `out`. Never allocates.
    /// The header counter is unused for discovery and always 0.
    pub fn encode(&self, out: &mut [u8; BEACON_PACKET_LEN]) {
        let n = Header {
            kind: PacketType::Discovery,
            counter: 0,
        }
        .write(out);
        let p = &mut out[n..];
        p[0..4].copy_from_slice(&BEACON_MAGIC);
        p[4] = PROTOCOL_VERSION;
        p[5..13].copy_from_slice(&self.fingerprint.0);
        p[13] = if self.pairing_open {
            FLAG_PAIRING_OPEN
        } else {
            0
        };
        p[14..16].copy_from_slice(&self.port.to_le_bytes());
    }

    /// Parses a complete received datagram as a beacon.
    pub fn decode(datagram: &[u8]) -> Result<Beacon, BeaconError> {
        let (header, payload) = Header::parse(datagram)?;
        if header.kind != PacketType::Discovery {
            return Err(BeaconError::NotDiscovery(header.kind));
        }
        Self::decode_payload(payload)
    }

    /// Parses a beacon payload (the part after [`Header::parse`]).
    /// Unknown flag bits are ignored so later versions can add flags.
    pub fn decode_payload(p: &[u8]) -> Result<Beacon, BeaconError> {
        if p.len() != BEACON_PAYLOAD_LEN {
            return Err(BeaconError::BadLength(p.len()));
        }
        if p[0..4] != BEACON_MAGIC {
            return Err(BeaconError::BadMagic);
        }
        if p[4] != PROTOCOL_VERSION {
            return Err(BeaconError::WrongVersion(p[4]));
        }
        let fingerprint = Fingerprint(p[5..13].try_into().expect("slice is 8 bytes"));
        let pairing_open = p[13] & FLAG_PAIRING_OPEN != 0;
        let port = u16::from_le_bytes([p[14], p[15]]);
        if port == 0 {
            return Err(BeaconError::BadPort);
        }
        Ok(Beacon {
            fingerprint,
            pairing_open,
            port,
        })
    }
}

/// Plaintext of an encrypted audio packet (M4+):
/// `seq u64 LE | capture_period u16 LE | FRAME_SAMPLES x i16 LE`.
///
/// The audio sequence number lives *inside* the ciphertext: the header
/// `counter` is the AEAD nonce and is shared with keepalives, so it has gaps
/// from the jitter buffer's point of view.
pub const AUDIO_PLAIN_LEN: usize = 8 + AUDIO_PAYLOAD_LEN;
/// Plaintext of an encrypted control packet: one opcode byte.
pub const CONTROL_PLAIN_LEN: usize = 1;
pub const CONTROL_KEEPALIVE: u8 = 0x01;
/// Larger control messages (remote settings, M9) start with this marker.
/// The header type byte is not authenticated, so this marker (plus a length
/// that never equals an audio packet) is what makes a decrypted plaintext a
/// control message: a relabelled audio packet can never parse as one.
pub const CONTROL_MAGIC: [u8; 4] = *b"LVC1";
/// Max plaintext of a control message including the marker (fits one
/// Ethernet frame after header + tag).
pub const MAX_CONTROL_LEN: usize = 1200;
const _: () = assert!(MAX_CONTROL_LEN > AUDIO_PLAIN_LEN);

pub fn encode_audio_plain(
    seq: u64,
    capture_period: u16,
    frame: &Frame,
    out: &mut [u8; AUDIO_PLAIN_LEN],
) {
    out[..8].copy_from_slice(&seq.to_le_bytes());
    out[8..10].copy_from_slice(&capture_period.to_le_bytes());
    for (dst, s) in out[10..].chunks_exact_mut(2).zip(frame.iter()) {
        dst.copy_from_slice(&s.to_le_bytes());
    }
}

/// Returns `(seq, capture_period)`; `None` unless `plain` has exactly the
/// audio length (the header type byte is not authenticated, so the length
/// is the real type check).
pub fn decode_audio_plain(plain: &[u8], frame: &mut Frame) -> Option<(u64, u16)> {
    if plain.len() != AUDIO_PLAIN_LEN {
        return None;
    }
    let seq = u64::from_le_bytes(plain[..8].try_into().ok()?);
    let period = decode_audio(&plain[8..], frame)?;
    Some((seq, period))
}

/// Recognises a discovery beacon from a LocalVoice build with *another*
/// protocol version, so the app can say "werk beide pc's bij" instead of
/// searching forever. Returns that version.
///
/// Relies on the one layout rule every version keeps: byte 0 is the version,
/// byte 1 the packet type (discovery = 0x01) and the payload starts with
/// [`BEACON_MAGIC`]. Never allocates.
pub fn foreign_beacon_version(datagram: &[u8]) -> Option<u8> {
    let v = *datagram.first()?;
    let is_beacon = datagram.get(1) == Some(&(PacketType::Discovery as u8))
        && datagram.get(HEADER_LEN..HEADER_LEN + 4) == Some(&BEACON_MAGIC[..]);
    (is_beacon && v != PROTOCOL_VERSION && v != 0).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_beacon() -> Beacon {
        Beacon {
            fingerprint: Fingerprint([1, 2, 3, 4, 5, 6, 7, 8]),
            pairing_open: true,
            port: PORT,
        }
    }

    #[test]
    fn beacon_roundtrip() {
        for pairing_open in [false, true] {
            let b = Beacon {
                pairing_open,
                ..sample_beacon()
            };
            let mut buf = [0u8; BEACON_PACKET_LEN];
            b.encode(&mut buf);
            assert_eq!(&buf[HEADER_LEN..HEADER_LEN + 4], b"LVOX");
            assert_eq!(Beacon::decode(&buf), Ok(b));
        }
        assert_eq!(BEACON_PACKET_LEN, 26);
        assert_eq!(Fingerprint([0xab; 8]).to_string(), "abababababababab");
    }

    #[test]
    fn foreign_beacons_are_recognised() {
        let mut good = [0u8; BEACON_PACKET_LEN];
        sample_beacon().encode(&mut good);
        assert_eq!(foreign_beacon_version(&good), None, "own version");
        let mut old = good;
        old[0] = 1;
        assert_eq!(foreign_beacon_version(&old), Some(1));
        let mut new = good;
        new[0] = PROTOCOL_VERSION + 1;
        new[HEADER_LEN + 4] = PROTOCOL_VERSION + 1;
        assert_eq!(foreign_beacon_version(&new), Some(PROTOCOL_VERSION + 1));
        // Not a beacon: other type, no magic, too short, junk.
        let mut audio = old;
        audio[1] = PacketType::Audio as u8;
        assert_eq!(foreign_beacon_version(&audio), None);
        let mut nomagic = old;
        nomagic[HEADER_LEN] = b'X';
        assert_eq!(foreign_beacon_version(&nomagic), None);
        assert_eq!(foreign_beacon_version(&old[..HEADER_LEN + 2]), None);
        assert_eq!(foreign_beacon_version(&[]), None);
        assert_eq!(foreign_beacon_version(&[0x55; 40]), None);
    }

    #[test]
    fn beacon_rejects_garbage() {
        let mut good = [0u8; BEACON_PACKET_LEN];
        sample_beacon().encode(&mut good);

        // Empty and random junk.
        assert_eq!(
            Beacon::decode(&[]),
            Err(BeaconError::Header(ParseError::TooShort))
        );
        assert!(Beacon::decode(&[0x55; 40]).is_err());
        assert!(Beacon::decode(&[1, 1, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());

        // Wrong header version.
        let mut b = good;
        b[0] = PROTOCOL_VERSION + 1;
        assert_eq!(
            Beacon::decode(&b),
            Err(BeaconError::Header(ParseError::WrongVersion(
                PROTOCOL_VERSION + 1
            )))
        );
        // Another packet type.
        let mut b = good;
        b[1] = PacketType::Audio as u8;
        assert_eq!(
            Beacon::decode(&b),
            Err(BeaconError::NotDiscovery(PacketType::Audio))
        );
        // Wrong magic.
        let mut b = good;
        b[HEADER_LEN] = b'X';
        assert_eq!(Beacon::decode(&b), Err(BeaconError::BadMagic));
        // Wrong version inside the payload.
        let mut b = good;
        b[HEADER_LEN + 4] = 9;
        assert_eq!(Beacon::decode(&b), Err(BeaconError::WrongVersion(9)));
        // Truncated and overlong.
        assert_eq!(
            Beacon::decode(&good[..BEACON_PACKET_LEN - 1]),
            Err(BeaconError::BadLength(BEACON_PAYLOAD_LEN - 1))
        );
        let mut long = good.to_vec();
        long.push(0);
        assert_eq!(
            Beacon::decode(&long),
            Err(BeaconError::BadLength(BEACON_PAYLOAD_LEN + 1))
        );
        // Port 0.
        let mut b = good;
        b[BEACON_PACKET_LEN - 2..].copy_from_slice(&[0, 0]);
        assert_eq!(Beacon::decode(&b), Err(BeaconError::BadPort));
    }

    #[test]
    fn beacon_ignores_unknown_flags() {
        let mut b = [0u8; BEACON_PACKET_LEN];
        Beacon {
            pairing_open: false,
            ..sample_beacon()
        }
        .encode(&mut b);
        b[HEADER_LEN + 13] = 0b1111_1110; // future flags, pairing bit clear
        assert!(!Beacon::decode(&b).unwrap().pairing_open);
        b[HEADER_LEN + 13] = 0xff;
        assert!(Beacon::decode(&b).unwrap().pairing_open);
    }

    #[test]
    fn frame_is_1ms_at_48k() {
        assert_eq!(FRAME_SAMPLES, 48);
        assert_eq!(FRAME_BYTES, 96);
        // Typical device periods are whole frames: no framing wait.
        for period in [144, 480, 96, 240] {
            assert_eq!(period % FRAME_SAMPLES, 0);
        }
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
    fn audio_plain_roundtrip() {
        let mut frame = [0i16; FRAME_SAMPLES];
        frame[7] = -1234;
        let mut buf = [0u8; AUDIO_PLAIN_LEN];
        encode_audio_plain(u64::MAX - 3, 128, &frame, &mut buf);
        let mut back = [0i16; FRAME_SAMPLES];
        assert_eq!(
            decode_audio_plain(&buf, &mut back),
            Some((u64::MAX - 3, 128))
        );
        assert_eq!(back, frame);
        assert_eq!(
            decode_audio_plain(&buf[..CONTROL_PLAIN_LEN], &mut back),
            None
        );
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
