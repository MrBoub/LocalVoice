//! Encryption and authentication for LocalVoice (milestone M4, spec decision D16).
//!
//! This module is *socket-free*: it only turns bytes into bytes. The session
//! layer decides when to send what, and over which socket.
//!
//! # The big picture
//!
//! ```text
//!  install ──► Identity (static X25519 keypair, kept in a KeyStore / DPAPI)
//!
//!  once ─────► Pairing  (Noise XX, 3 messages)
//!              both users compare a 4-digit SAS; if equal, each side stores
//!              the other's public key (`remote_static()`).
//!
//!  each run ─► SessionHandshake (Noise KK, 2 messages, fresh ephemerals)
//!              ──► Transport: ChaCha20-Poly1305 with the packet `counter`
//!                  as explicit nonce, plus a ReplayWindow on the receive side.
//! ```
//!
//! * [`identity`] - [`Identity`] and its fingerprint (used in discovery beacons).
//! * [`keystore`] - where the private key lives ([`FileKeyStore`], and
//!   `DpapiKeyStore` on Windows).
//! * [`handshake`] - the wire sub-types of handshake packets, [`Pairing`] and
//!   [`SessionHandshake`].
//! * [`transport`] - [`Transport`] (seal/open of audio and control packets)
//!   and [`ReplayWindow`].
//!
//! All the cryptography itself comes from the `snow` crate (a well-reviewed
//! implementation of the Noise Protocol Framework). This module only adds the
//! LocalVoice-specific glue: message framing, the SAS, the replay window and
//! nonce management.

pub mod handshake;
pub mod identity;
pub mod keystore;
pub mod transport;

pub use handshake::{decode_handshake, encode_handshake, HandshakeKind, Pairing, SessionHandshake};
pub use identity::{fingerprint, Fingerprint, Identity, PublicKey, KEY_LEN};
#[cfg(windows)]
pub use keystore::DpapiKeyStore;
pub use keystore::{FileKeyStore, KeyStore};
pub use transport::{ReplayWindow, Transport, REPLAY_WINDOW, TAG_LEN};

use std::fmt;

/// Everything that can go wrong in this module. None of these ever panic:
/// malformed or hostile input always ends up as one of these values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    /// Input bytes have the wrong length or an unknown sub-type.
    Malformed,
    /// A well-formed handshake message arrived that does not fit the current
    /// step (wrong sub-type, not our turn, or the handshake is already done).
    /// The handshake state is untouched, so the caller may simply ignore it
    /// (e.g. a duplicated UDP packet).
    UnexpectedMessage,
    /// The cryptographic handshake failed: bad MAC, wrong static key, or a
    /// broken pairing commitment. The handshake is dead; start a new one.
    HandshakeFailed,
    /// A result was requested before the handshake finished.
    NotFinished,
    /// The AEAD tag did not verify: the packet was forged, corrupted, or
    /// encrypted under another key or counter.
    Decrypt,
    /// The counter was already received (replayed or duplicated packet).
    Replayed,
    /// The counter is older than the replay window can remember.
    TooOld,
    /// The output buffer is too small for the result.
    BufferTooSmall,
    /// The send counter has run out (would take ~10^11 years at 200 pkt/s).
    CounterExhausted,
    /// The operating system's random number generator failed.
    Rng,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            CryptoError::Malformed => "malformed message",
            CryptoError::UnexpectedMessage => "unexpected handshake message",
            CryptoError::HandshakeFailed => "handshake failed",
            CryptoError::NotFinished => "handshake not finished",
            CryptoError::Decrypt => "decryption failed (bad tag)",
            CryptoError::Replayed => "replayed packet",
            CryptoError::TooOld => "packet older than replay window",
            CryptoError::BufferTooSmall => "output buffer too small",
            CryptoError::CounterExhausted => "send counter exhausted",
            CryptoError::Rng => "random number generator failed",
        };
        f.write_str(s)
    }
}

impl std::error::Error for CryptoError {}
