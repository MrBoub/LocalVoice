//! Handshakes: one-time pairing (Noise `XX` + SAS) and per-connection
//! session setup (Noise `KK`).
//!
//! # Wire format
//!
//! Handshake messages travel in packets of type
//! [`PacketType::Handshake`](crate::protocol::PacketType::Handshake) (0x02).
//! Their payload (everything after the 10-byte header) is:
//!
//! ```text
//! | sub-type u8 | Noise message (fixed length per sub-type) |
//! ```
//!
//! | sub-type        | dir     | Noise tokens          | payload           | total bytes |
//! |-----------------|---------|-----------------------|-------------------|-------------|
//! | 0x01 PairMsg1   | I → R   | `e`                   | commitment (32)   | 1 + 64      |
//! | 0x02 PairMsg2   | R → I   | `e, ee, s, es`        | empty             | 1 + 96      |
//! | 0x03 PairMsg3   | I → R   | `s, se`               | nonce (32)        | 1 + 96      |
//! | 0x11 SessionMsg1| I → R   | `e, es, ss`           | empty             | 1 + 48      |
//! | 0x12 SessionMsg2| R → I   | `e, ee, se`           | empty             | 1 + 48      |
//!
//! The header's `counter` field is not used by handshakes (send 0).
//!
//! The state machines below ([`Pairing`], [`SessionHandshake`]) produce and
//! consume exactly this payload, so sending a message is:
//!
//! ```text
//! let n = Header { kind: PacketType::Handshake, counter: 0 }.write(&mut buf);
//! let m = hs.write_message(&mut buf[n..])?;
//! socket.send(&buf[..n + m]);
//! ```
//!
//! # Why the pairing carries a commitment
//!
//! A 4-digit SAS only gives "1 in 10 000" against a man-in-the-middle if the
//! attacker cannot *choose* the code. With plain XX, the initiator sends its
//! static key last, so a MITM acting as initiator towards the victim can try
//! thousands of freshly generated static keys offline until the SAS of that
//! connection equals the SAS of its other connection. That takes milliseconds.
//!
//! The fix (the same trick as ZRTP and Bluetooth numeric comparison) is a
//! *commitment*: in message 1 the initiator sends
//! `BLAKE2s(label | initiator static key | random nonce)`, and only reveals the
//! nonce in message 3. Message 3 is then fully determined before the
//! responder picks its random ephemeral key, and the responder cannot predict
//! the final handshake hash because it doesn't know the nonce. Neither side
//! can steer the SAS, so a MITM's chance really is 1 in 10 000 per (visible)
//! attempt.

use blake2::{Blake2s256, Digest};
use snow::{Builder, HandshakeState};
use zeroize::Zeroizing;

use super::identity::{Identity, PublicKey, KEY_LEN};
use super::transport::Transport;
use super::CryptoError;
use crate::protocol::PROTOCOL_VERSION;

const PAIR_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const SESSION_PARAMS: &str = "Noise_KK_25519_ChaChaPoly_BLAKE2s";

/// Bound into every handshake hash: a LocalVoice handshake can never be
/// confused with another protocol's, or with another LocalVoice version's.
const PAIR_PROLOGUE: &[u8] = b"LocalVoice pair";
const SESSION_PROLOGUE: &[u8] = b"LocalVoice session";

const COMMIT_LABEL: &[u8] = b"LocalVoice pair commitment v1";
const SAS_LABEL: &[u8] = b"LocalVoice SAS v1";

/// Noise AEAD tag length inside handshake messages.
const HS_TAG: usize = 16;

/// Largest handshake payload (sub-type byte included). Size buffers with it.
pub const MAX_HANDSHAKE_LEN: usize = 1 + 96;

/// Sub-type byte of a handshake packet payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HandshakeKind {
    PairMsg1 = 0x01,
    PairMsg2 = 0x02,
    PairMsg3 = 0x03,
    SessionMsg1 = 0x11,
    SessionMsg2 = 0x12,
}

impl HandshakeKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::PairMsg1),
            0x02 => Some(Self::PairMsg2),
            0x03 => Some(Self::PairMsg3),
            0x11 => Some(Self::SessionMsg1),
            0x12 => Some(Self::SessionMsg2),
            _ => None,
        }
    }

    /// Length of the Noise message for this sub-type (without the sub-type byte).
    pub const fn noise_len(self) -> usize {
        match self {
            // e (32) + plaintext commitment (32); no key yet, so no tag.
            Self::PairMsg1 => KEY_LEN + 32,
            // e (32) + encrypted s (32 + 16) + empty payload tag (16).
            Self::PairMsg2 => KEY_LEN + KEY_LEN + HS_TAG + HS_TAG,
            // encrypted s (32 + 16) + encrypted nonce (32 + 16).
            Self::PairMsg3 => KEY_LEN + HS_TAG + 32 + HS_TAG,
            // e (32) + empty payload tag (16).
            Self::SessionMsg1 | Self::SessionMsg2 => KEY_LEN + HS_TAG,
        }
    }

    /// Total length of the handshake payload (sub-type byte included).
    pub const fn wire_len(self) -> usize {
        1 + self.noise_len()
    }

    /// True for the messages that start a new handshake on the receiving
    /// side, i.e. the ones a listener should create a responder for.
    pub const fn is_first(self) -> bool {
        matches!(self, Self::PairMsg1 | Self::SessionMsg1)
    }
}

/// Splits a handshake packet payload into sub-type and Noise message,
/// checking that the length is exactly right for the sub-type.
pub fn decode_handshake(payload: &[u8]) -> Result<(HandshakeKind, &[u8]), CryptoError> {
    let (&first, rest) = payload.split_first().ok_or(CryptoError::Malformed)?;
    let kind = HandshakeKind::from_u8(first).ok_or(CryptoError::Malformed)?;
    if rest.len() != kind.noise_len() {
        return Err(CryptoError::Malformed);
    }
    Ok((kind, rest))
}

/// Writes `| kind | noise_msg |` into `out`; returns the bytes written.
pub fn encode_handshake(
    kind: HandshakeKind,
    noise_msg: &[u8],
    out: &mut [u8],
) -> Result<usize, CryptoError> {
    if noise_msg.len() != kind.noise_len() {
        return Err(CryptoError::Malformed);
    }
    let len = kind.wire_len();
    let out = out.get_mut(..len).ok_or(CryptoError::BufferTooSmall)?;
    out[0] = kind as u8;
    out[1..].copy_from_slice(noise_msg);
    Ok(len)
}

fn prologue(label: &[u8]) -> Vec<u8> {
    let mut p = label.to_vec();
    p.push(PROTOCOL_VERSION);
    p
}

/// Shared plumbing of both handshakes: walks through a fixed list of message
/// kinds, frames them, and kills the handshake on any cryptographic failure.
struct Driver {
    hs: HandshakeState,
    kinds: &'static [HandshakeKind],
    /// Index into `kinds` of the next message to send or receive.
    step: usize,
    failed: bool,
}

impl Driver {
    fn new(
        params: &str,
        prologue_label: &[u8],
        local: &Identity,
        remote: Option<&PublicKey>,
        initiator: bool,
        kinds: &'static [HandshakeKind],
    ) -> Result<Self, CryptoError> {
        let params = params.parse().map_err(|_| CryptoError::HandshakeFailed)?;
        let prologue = prologue(prologue_label);
        let mut b = Builder::new(params)
            .local_private_key(local.private_key())
            .prologue(&prologue);
        if let Some(r) = remote {
            b = b.remote_public_key(r);
        }
        let hs = if initiator {
            b.build_initiator()
        } else {
            b.build_responder()
        }
        .map_err(|_| CryptoError::HandshakeFailed)?;
        Ok(Driver {
            hs,
            kinds,
            step: 0,
            failed: false,
        })
    }

    fn alive(&self) -> Result<(), CryptoError> {
        if self.failed {
            Err(CryptoError::HandshakeFailed)
        } else {
            Ok(())
        }
    }

    fn is_finished(&self) -> bool {
        !self.failed && self.hs.is_handshake_finished()
    }

    fn is_my_turn(&self) -> bool {
        !self.failed && !self.hs.is_handshake_finished() && self.hs.is_my_turn()
    }

    /// Marks the handshake dead and returns the error to propagate.
    fn fail(&mut self) -> CryptoError {
        self.failed = true;
        CryptoError::HandshakeFailed
    }

    fn write(&mut self, payload: &[u8], out: &mut [u8]) -> Result<usize, CryptoError> {
        self.alive()?;
        if !self.is_my_turn() {
            return Err(CryptoError::UnexpectedMessage);
        }
        let kind = self.kinds[self.step];
        let len = kind.wire_len();
        let out = out.get_mut(..len).ok_or(CryptoError::BufferTooSmall)?;
        // snow insists on room for a tag even in message 1, which has none,
        // so write into a roomier scratch buffer and copy the exact bytes.
        let mut scratch = [0u8; MAX_HANDSHAKE_LEN + HS_TAG];
        match self.hs.write_message(payload, &mut scratch) {
            Ok(n) if n == kind.noise_len() => {}
            _ => return Err(self.fail()),
        }
        out[0] = kind as u8;
        out[1..].copy_from_slice(&scratch[..len - 1]);
        self.step += 1;
        Ok(len)
    }

    /// Returns the kind that was read and the decrypted payload length
    /// (written into `payload`).
    fn read(&mut self, msg: &[u8], payload: &mut [u8]) -> Result<usize, CryptoError> {
        self.alive()?;
        let (kind, body) = decode_handshake(msg)?;
        if self.hs.is_handshake_finished()
            || self.hs.is_my_turn()
            || self.kinds.get(self.step) != Some(&kind)
        {
            // Not touching the Noise state: a stray or duplicated packet
            // must not kill a handshake that is otherwise going fine.
            return Err(CryptoError::UnexpectedMessage);
        }
        match self.hs.read_message(body, payload) {
            Ok(n) => {
                self.step += 1;
                Ok(n)
            }
            Err(_) => Err(self.fail()),
        }
    }

    fn remote_static(&self) -> Result<PublicKey, CryptoError> {
        self.hs
            .get_remote_static()
            .and_then(|s| s.try_into().ok())
            .ok_or(CryptoError::NotFinished)
    }
}

// ---------------------------------------------------------------------------
// Pairing (XX + SAS)
// ---------------------------------------------------------------------------

const PAIR_KINDS: &[HandshakeKind] = &[
    HandshakeKind::PairMsg1,
    HandshakeKind::PairMsg2,
    HandshakeKind::PairMsg3,
];

/// One-time pairing of two installs (Noise `XX`).
///
/// Drive it like this (I = initiator, the PC where the user clicked
/// "Koppelen…"; R = the other one):
///
/// ```text
/// I: write_message -> PairMsg1 ─────►  R: Pairing::responder, read_message
/// I: read_message  ◄───── PairMsg2     R: write_message
/// I: write_message -> PairMsg3 ─────►  R: read_message
/// both: is_finished() == true; show sas() and ask the user to confirm
/// ```
///
/// Only after the user confirmed the code on *both* PCs should
/// [`Pairing::remote_static`] be stored as the paired peer.
pub struct Pairing {
    driver: Driver,
    initiator: bool,
    /// Initiator: the secret nonce committed to in message 1.
    nonce: Zeroizing<[u8; 32]>,
    /// Responder: the commitment received in message 1.
    commitment: [u8; 32],
}

fn commitment(initiator_static: &PublicKey, nonce: &[u8; 32]) -> [u8; 32] {
    Blake2s256::new()
        .chain_update(COMMIT_LABEL)
        .chain_update(initiator_static)
        .chain_update(nonce)
        .finalize()
        .into()
}

impl Pairing {
    pub fn initiator(local: &Identity) -> Result<Self, CryptoError> {
        let mut nonce = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(&mut nonce[..]).map_err(|_| CryptoError::Rng)?;
        let commitment = commitment(local.public_key(), &nonce);
        Ok(Pairing {
            driver: Driver::new(PAIR_PARAMS, PAIR_PROLOGUE, local, None, true, PAIR_KINDS)?,
            initiator: true,
            nonce,
            commitment,
        })
    }

    pub fn responder(local: &Identity) -> Result<Self, CryptoError> {
        Ok(Pairing {
            driver: Driver::new(PAIR_PARAMS, PAIR_PROLOGUE, local, None, false, PAIR_KINDS)?,
            initiator: false,
            nonce: Zeroizing::new([0u8; 32]),
            commitment: [0u8; 32],
        })
    }

    /// Writes the next handshake payload (sub-type byte included) into
    /// `out` (at least [`MAX_HANDSHAKE_LEN`] bytes); returns its length.
    pub fn write_message(&mut self, out: &mut [u8]) -> Result<usize, CryptoError> {
        let payload: &[u8] = match (self.initiator, self.driver.step) {
            (true, 0) => &self.commitment,
            (true, 2) => &self.nonce[..],
            _ => &[],
        };
        // Copy so `self.driver` can be borrowed mutably.
        let mut buf = Zeroizing::new([0u8; 32]);
        let n = payload.len();
        buf[..n].copy_from_slice(payload);
        self.driver.write(&buf[..n], out)
    }

    /// Processes a received handshake payload (sub-type byte included).
    pub fn read_message(&mut self, msg: &[u8]) -> Result<(), CryptoError> {
        let step = self.driver.step;
        let mut payload = Zeroizing::new([0u8; MAX_HANDSHAKE_LEN]);
        let n = self.driver.read(msg, &mut payload[..])?;
        match (self.initiator, step) {
            // R receives message 1: remember the commitment.
            (false, 0) if n == 32 => self.commitment.copy_from_slice(&payload[..32]),
            // I receives message 2: nothing in the payload.
            (true, 1) if n == 0 => {}
            // R receives message 3: the revealed nonce must match the
            // commitment for the static key the initiator just sent.
            (false, 2) if n == 32 => {
                let nonce: [u8; 32] = payload[..32].try_into().expect("32 bytes");
                let rs = self.driver.remote_static()?;
                if commitment(&rs, &nonce) != self.commitment {
                    return Err(self.driver.fail());
                }
            }
            _ => return Err(self.driver.fail()),
        }
        Ok(())
    }

    /// True when we should call [`Pairing::write_message`] next.
    pub fn is_my_turn(&self) -> bool {
        self.driver.is_my_turn()
    }

    /// True once all three messages went through without error.
    pub fn is_finished(&self) -> bool {
        self.driver.is_finished()
    }

    /// True if the handshake hit a cryptographic error and is dead.
    pub fn is_failed(&self) -> bool {
        self.driver.failed
    }

    /// The 4-digit short authentication string (0..=9999; show it with
    /// `format!("{:04}", sas)`). Identical on both PCs if, and only if, no
    /// one tampered with the handshake (up to a 1-in-10 000 lucky guess).
    ///
    /// It is a one-way hash of the Noise handshake hash: it is never used as,
    /// or derived into, key material.
    pub fn sas(&self) -> Result<u16, CryptoError> {
        if !self.is_finished() {
            return Err(CryptoError::NotFinished);
        }
        let digest = Blake2s256::new()
            .chain_update(SAS_LABEL)
            .chain_update(self.driver.hs.get_handshake_hash())
            .finalize();
        let n = u64::from_le_bytes(digest[..8].try_into().expect("8 bytes"));
        // 2^64 mod 10 000 bias is ~10^-15: irrelevant.
        Ok((n % 10_000) as u16)
    }

    /// The peer's static public key, to be stored once the SAS is confirmed.
    pub fn remote_static(&self) -> Result<PublicKey, CryptoError> {
        if !self.is_finished() {
            return Err(CryptoError::NotFinished);
        }
        self.driver.remote_static()
    }
}

// ---------------------------------------------------------------------------
// Session (KK)
// ---------------------------------------------------------------------------

const SESSION_KINDS: &[HandshakeKind] = &[HandshakeKind::SessionMsg1, HandshakeKind::SessionMsg2];

/// Per-connection key agreement between two already-paired installs
/// (Noise `KK`: both sides know each other's static key in advance).
///
/// ```text
/// I: write_message -> SessionMsg1 ─────►  R: SessionHandshake::responder, read_message
/// I: read_message  ◄───── SessionMsg2     R: write_message
/// both: into_transport()
/// ```
///
/// Every run uses fresh ephemeral keys, so every session (and each direction
/// within it) gets brand-new transport keys, and counters can safely restart
/// at 0.
///
/// A message from anyone holding a different static key than `remote`
/// fails with [`CryptoError::HandshakeFailed`].
///
/// Note for the responder: `SessionMsg1` can be *replayed* by an attacker.
/// That is harmless (they cannot derive the keys), but it means the
/// responder only knows the initiator is really there once the first packet
/// from it decrypts under the new [`Transport`].
pub struct SessionHandshake {
    driver: Driver,
    remote: PublicKey,
}

impl SessionHandshake {
    pub fn initiator(local: &Identity, remote: &PublicKey) -> Result<Self, CryptoError> {
        Self::new(local, remote, true)
    }

    pub fn responder(local: &Identity, remote: &PublicKey) -> Result<Self, CryptoError> {
        Self::new(local, remote, false)
    }

    fn new(local: &Identity, remote: &PublicKey, initiator: bool) -> Result<Self, CryptoError> {
        Ok(SessionHandshake {
            driver: Driver::new(
                SESSION_PARAMS,
                SESSION_PROLOGUE,
                local,
                Some(remote),
                initiator,
                SESSION_KINDS,
            )?,
            remote: *remote,
        })
    }

    /// Writes the next handshake payload (sub-type byte included) into
    /// `out` (at least [`MAX_HANDSHAKE_LEN`] bytes); returns its length.
    pub fn write_message(&mut self, out: &mut [u8]) -> Result<usize, CryptoError> {
        self.driver.write(&[], out)
    }

    /// Processes a received handshake payload (sub-type byte included).
    pub fn read_message(&mut self, msg: &[u8]) -> Result<(), CryptoError> {
        let mut payload = [0u8; MAX_HANDSHAKE_LEN];
        let n = self.driver.read(msg, &mut payload)?;
        if n != 0 {
            return Err(self.driver.fail());
        }
        Ok(())
    }

    pub fn is_my_turn(&self) -> bool {
        self.driver.is_my_turn()
    }

    pub fn is_finished(&self) -> bool {
        self.driver.is_finished()
    }

    pub fn is_failed(&self) -> bool {
        self.driver.failed
    }

    /// Turns the finished handshake into the packet encryptor/decryptor.
    pub fn into_transport(self) -> Result<Transport, CryptoError> {
        if !self.is_finished() {
            return Err(CryptoError::NotFinished);
        }
        let state = self
            .driver
            .hs
            .into_stateless_transport_mode()
            .map_err(|_| CryptoError::HandshakeFailed)?;
        Ok(Transport::new(state, self.remote))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Runs a full pairing; returns (initiator, responder).
    fn pair(a: &Identity, b: &Identity) -> (Pairing, Pairing) {
        let mut i = Pairing::initiator(a).unwrap();
        let mut r = Pairing::responder(b).unwrap();
        let mut buf = [0u8; MAX_HANDSHAKE_LEN];

        assert!(i.is_my_turn() && !r.is_my_turn());
        let n = i.write_message(&mut buf).unwrap();
        assert_eq!(n, HandshakeKind::PairMsg1.wire_len());
        r.read_message(&buf[..n]).unwrap();

        let n = r.write_message(&mut buf).unwrap();
        assert_eq!(n, HandshakeKind::PairMsg2.wire_len());
        i.read_message(&buf[..n]).unwrap();

        let n = i.write_message(&mut buf).unwrap();
        assert_eq!(n, HandshakeKind::PairMsg3.wire_len());
        assert!(i.is_finished() && !r.is_finished());
        r.read_message(&buf[..n]).unwrap();
        assert!(r.is_finished());
        (i, r)
    }

    #[test]
    fn message_sizes() {
        assert_eq!(HandshakeKind::PairMsg1.wire_len(), 65);
        assert_eq!(HandshakeKind::PairMsg2.wire_len(), 97);
        assert_eq!(HandshakeKind::PairMsg3.wire_len(), 97);
        assert_eq!(HandshakeKind::SessionMsg1.wire_len(), 49);
        assert_eq!(HandshakeKind::SessionMsg2.wire_len(), 49);
        assert_eq!(MAX_HANDSHAKE_LEN, 97);
    }

    #[test]
    fn xx_pairing_gives_same_sas_and_correct_keys() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let (i, r) = pair(&a, &b);
        let sas = i.sas().unwrap();
        assert_eq!(sas, r.sas().unwrap());
        assert!(sas < 10_000);
        assert_eq!(&i.remote_static().unwrap(), b.public_key());
        assert_eq!(&r.remote_static().unwrap(), a.public_key());
    }

    #[test]
    fn sas_differs_between_pairings() {
        // Fresh ephemerals and nonces each time; over 8 runs at least two
        // distinct codes is all but certain (collision chance ~10^-28).
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let codes: std::collections::HashSet<u16> =
            (0..8).map(|_| pair(&a, &b).0.sas().unwrap()).collect();
        assert!(codes.len() > 1);
    }

    #[test]
    fn mitm_pairing_is_caught_by_sas() {
        // Eve sits in the middle and runs one pairing with A and another
        // with B. Each victim ends up with *Eve's* key, and the two codes
        // shown to the users differ (except with probability 1/10 000 per
        // attempt; three attempts make a flaky test ~10^-12).
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let eve = Identity::generate().unwrap();
        let mismatches = (0..3)
            .filter(|_| {
                let (a_side, _eve_r) = pair(&a, &eve);
                let (_eve_i, b_side) = pair(&eve, &b);
                assert_eq!(&a_side.remote_static().unwrap(), eve.public_key());
                assert_eq!(&b_side.remote_static().unwrap(), eve.public_key());
                a_side.sas().unwrap() != b_side.sas().unwrap()
            })
            .count();
        assert!(mismatches > 0);
    }

    #[test]
    fn results_unavailable_before_finish() {
        let a = Identity::generate().unwrap();
        let p = Pairing::initiator(&a).unwrap();
        assert_eq!(p.sas(), Err(CryptoError::NotFinished));
        assert_eq!(p.remote_static(), Err(CryptoError::NotFinished));
        let s = SessionHandshake::initiator(&a, a.public_key()).unwrap();
        assert!(matches!(s.into_transport(), Err(CryptoError::NotFinished)));
    }

    #[test]
    fn pairing_rejects_broken_commitment() {
        // A tampered nonce in message 3 can't be produced by an outsider
        // (it is encrypted), but the check must hold anyway. We simulate an
        // initiator that cheats by changing its nonce after committing.
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let mut i = Pairing::initiator(&a).unwrap();
        let mut r = Pairing::responder(&b).unwrap();
        let mut buf = [0u8; MAX_HANDSHAKE_LEN];
        let n = i.write_message(&mut buf).unwrap();
        r.read_message(&buf[..n]).unwrap();
        let n = r.write_message(&mut buf).unwrap();
        i.read_message(&buf[..n]).unwrap();
        i.nonce[0] ^= 1; // cheat
        let n = i.write_message(&mut buf).unwrap();
        assert_eq!(r.read_message(&buf[..n]), Err(CryptoError::HandshakeFailed));
        assert!(r.is_failed() && !r.is_finished());
        assert_eq!(r.sas(), Err(CryptoError::NotFinished));
    }

    #[test]
    fn pairing_rejects_tampered_messages() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        // Flip one byte in message 2 (inside the encrypted static key).
        let mut i = Pairing::initiator(&a).unwrap();
        let mut r = Pairing::responder(&b).unwrap();
        let mut buf = [0u8; MAX_HANDSHAKE_LEN];
        let n = i.write_message(&mut buf).unwrap();
        r.read_message(&buf[..n]).unwrap();
        let n = r.write_message(&mut buf).unwrap();
        buf[50] ^= 0x80;
        assert_eq!(i.read_message(&buf[..n]), Err(CryptoError::HandshakeFailed));
        // A dead handshake stays dead.
        assert!(i.is_failed());
        assert_eq!(i.write_message(&mut buf), Err(CryptoError::HandshakeFailed));
    }

    #[test]
    fn malformed_handshake_messages_are_errors() {
        let a = Identity::generate().unwrap();
        let mut r = Pairing::responder(&a).unwrap();
        // Empty, unknown sub-type, wrong lengths.
        assert_eq!(r.read_message(&[]), Err(CryptoError::Malformed));
        assert_eq!(r.read_message(&[0x7f; 65]), Err(CryptoError::Malformed));
        assert_eq!(r.read_message(&[0x01; 64]), Err(CryptoError::Malformed));
        assert_eq!(r.read_message(&[0x01; 66]), Err(CryptoError::Malformed));
        // Right shape, wrong step: ignored without killing the handshake.
        let mut msg3 = [0u8; 97];
        msg3[0] = HandshakeKind::PairMsg3 as u8;
        assert_eq!(r.read_message(&msg3), Err(CryptoError::UnexpectedMessage));
        let mut kk = [0u8; 49];
        kk[0] = HandshakeKind::SessionMsg1 as u8;
        assert_eq!(r.read_message(&kk), Err(CryptoError::UnexpectedMessage));
        assert!(!r.is_failed());
        // Not our turn to write.
        let mut buf = [0u8; MAX_HANDSHAKE_LEN];
        assert_eq!(
            r.write_message(&mut buf),
            Err(CryptoError::UnexpectedMessage)
        );
        // Random bytes in a valid frame: message 1 has no MAC, so any 32
        // bytes are a valid ephemeral key; must still not panic.
        let mut junk = [0x5au8; 65];
        junk[0] = HandshakeKind::PairMsg1 as u8;
        assert!(r.read_message(&junk).is_ok());

        // An initiator fed random bytes as message 2 fails cleanly.
        let mut i = Pairing::initiator(&a).unwrap();
        let n = i.write_message(&mut buf).unwrap();
        assert_eq!(n, 65);
        let mut junk2 = [0xa5u8; 97];
        junk2[0] = HandshakeKind::PairMsg2 as u8;
        assert_eq!(i.read_message(&junk2), Err(CryptoError::HandshakeFailed));

        // Too-small output buffer.
        let mut i = Pairing::initiator(&a).unwrap();
        assert_eq!(
            i.write_message(&mut buf[..10]),
            Err(CryptoError::BufferTooSmall)
        );
        assert!(!i.is_failed());

        // Session handshake with junk.
        let mut s = SessionHandshake::responder(&a, a.public_key()).unwrap();
        let mut junk3 = [0x33u8; 49];
        junk3[0] = HandshakeKind::SessionMsg1 as u8;
        assert_eq!(s.read_message(&junk3), Err(CryptoError::HandshakeFailed));
        assert_eq!(s.read_message(&[0x11]), Err(CryptoError::HandshakeFailed));
    }

    #[test]
    fn duplicate_message_is_ignored() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let mut i = Pairing::initiator(&a).unwrap();
        let mut r = Pairing::responder(&b).unwrap();
        let mut buf = [0u8; MAX_HANDSHAKE_LEN];
        let n = i.write_message(&mut buf).unwrap();
        let msg1 = buf[..n].to_vec();
        r.read_message(&msg1).unwrap();
        // UDP duplicated message 1: the responder must ignore it.
        assert_eq!(r.read_message(&msg1), Err(CryptoError::UnexpectedMessage));
        let n = r.write_message(&mut buf).unwrap();
        i.read_message(&buf[..n]).unwrap();
        let n = i.write_message(&mut buf).unwrap();
        r.read_message(&buf[..n]).unwrap();
        assert_eq!(i.sas().unwrap(), r.sas().unwrap());
    }

    #[test]
    fn encode_decode_roundtrip() {
        let noise = [7u8; 48];
        let mut out = [0u8; 64];
        let n = encode_handshake(HandshakeKind::SessionMsg2, &noise, &mut out).unwrap();
        assert_eq!(n, 49);
        let (k, body) = decode_handshake(&out[..n]).unwrap();
        assert_eq!(k, HandshakeKind::SessionMsg2);
        assert_eq!(body, &noise);
        assert_eq!(
            encode_handshake(HandshakeKind::SessionMsg2, &noise[..47], &mut out),
            Err(CryptoError::Malformed)
        );
        assert_eq!(
            encode_handshake(HandshakeKind::SessionMsg2, &noise, &mut out[..48]),
            Err(CryptoError::BufferTooSmall)
        );
        assert!(HandshakeKind::PairMsg1.is_first());
        assert!(HandshakeKind::SessionMsg1.is_first());
        assert!(!HandshakeKind::SessionMsg2.is_first());
    }

    /// Runs a KK handshake; returns the two transports (initiator, responder).
    pub(crate) fn session(a: &Identity, b: &Identity) -> (Transport, Transport) {
        let mut i = SessionHandshake::initiator(a, b.public_key()).unwrap();
        let mut r = SessionHandshake::responder(b, a.public_key()).unwrap();
        let mut buf = [0u8; MAX_HANDSHAKE_LEN];
        let n = i.write_message(&mut buf).unwrap();
        assert_eq!(n, 49);
        r.read_message(&buf[..n]).unwrap();
        let n = r.write_message(&mut buf).unwrap();
        assert_eq!(n, 49);
        i.read_message(&buf[..n]).unwrap();
        assert!(i.is_finished() && r.is_finished());
        (i.into_transport().unwrap(), r.into_transport().unwrap())
    }

    #[test]
    fn kk_session_completes() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let (ti, tr) = session(&a, &b);
        assert_eq!(ti.remote_static(), b.public_key());
        assert_eq!(tr.remote_static(), a.public_key());
    }

    #[test]
    fn kk_rejects_impostor_initiator() {
        // B is paired with A. Eve (who knows A's and B's public keys) tries
        // to start a session with B.
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let eve = Identity::generate().unwrap();
        let mut e = SessionHandshake::initiator(&eve, b.public_key()).unwrap();
        let mut r = SessionHandshake::responder(&b, a.public_key()).unwrap();
        let mut buf = [0u8; MAX_HANDSHAKE_LEN];
        let n = e.write_message(&mut buf).unwrap();
        assert_eq!(r.read_message(&buf[..n]), Err(CryptoError::HandshakeFailed));
        assert!(r.is_failed());
    }

    #[test]
    fn kk_rejects_impostor_responder() {
        // A wants to talk to B, but Eve answers (pretending to be B).
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let eve = Identity::generate().unwrap();
        let mut i = SessionHandshake::initiator(&a, b.public_key()).unwrap();
        let mut e = SessionHandshake::responder(&eve, a.public_key()).unwrap();
        let mut buf = [0u8; MAX_HANDSHAKE_LEN];
        let n = i.write_message(&mut buf).unwrap();
        // Eve cannot even read message 1: it is keyed to B's static key.
        assert_eq!(e.read_message(&buf[..n]), Err(CryptoError::HandshakeFailed));

        // And a forged message 2 from Eve (built with her own key and her
        // own idea of the transcript) is rejected by A.
        let mut e2 = SessionHandshake::initiator(&eve, a.public_key()).unwrap();
        let mut a_resp = SessionHandshake::responder(&a, eve.public_key()).unwrap();
        let n = e2.write_message(&mut buf).unwrap();
        a_resp.read_message(&buf[..n]).unwrap();
        let n = a_resp.write_message(&mut buf).unwrap();
        assert_eq!(i.read_message(&buf[..n]), Err(CryptoError::HandshakeFailed));
        assert!(i.is_failed());
    }

    #[test]
    fn paired_keys_then_session() {
        // End to end: pair, then use the learned keys for KK.
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let (pi, pr) = pair(&a, &b);
        let b_pub = pi.remote_static().unwrap();
        let a_pub = pr.remote_static().unwrap();
        let mut i = SessionHandshake::initiator(&a, &b_pub).unwrap();
        let mut r = SessionHandshake::responder(&b, &a_pub).unwrap();
        let mut buf = [0u8; MAX_HANDSHAKE_LEN];
        let n = i.write_message(&mut buf).unwrap();
        r.read_message(&buf[..n]).unwrap();
        let n = r.write_message(&mut buf).unwrap();
        i.read_message(&buf[..n]).unwrap();
        assert!(i.into_transport().is_ok() && r.into_transport().is_ok());
    }
}
