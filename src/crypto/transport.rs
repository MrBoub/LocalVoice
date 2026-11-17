//! Packet encryption after a finished [`SessionHandshake`](super::SessionHandshake).
//!
//! Every encrypted packet (audio, keepalive/control) looks like:
//!
//! ```text
//! | ver u8 | type u8 | counter u64 LE | ciphertext | Poly1305 tag (16) |
//! ```
//!
//! The `counter` in the header is the ChaCha20-Poly1305 nonce. The golden rule
//! of AEAD is: **never encrypt two messages with the same (key, nonce)**.
//! We get that from two facts:
//!
//! * every session has fresh keys (fresh ephemerals in the KK handshake),
//!   and the two directions use different keys (Noise "split");
//! * within a session, each side takes counters from [`Transport::next_send_counter`],
//!   which starts at 0 and only goes up.
//!
//! So restarting the app, or reconnecting, can never repeat a (key, nonce).
//!
//! On the receive side the counter also drives the [`ReplayWindow`], which
//! rejects duplicated or replayed packets while tolerating UDP reordering.
//!
//! `seal`/`open` work on caller buffers and never allocate, so they are safe
//! for the realtime audio threads. A [`Transport`] is `Send + Sync`: put it in
//! an `Arc` and share it between the TX and RX threads.
//!
//! Note: only the payload is authenticated, not the `ver`/`type` header bytes
//! (snow's `StatelessTransportState` has no associated-data input). The
//! counter is covered implicitly because it is the nonce. See the M4
//! integration notes: the receiver must check the decrypted length per type.

use std::sync::atomic::{AtomicU64, Ordering};

use snow::StatelessTransportState;

use super::identity::PublicKey;
use super::CryptoError;

/// Poly1305 tag length appended to every ciphertext.
pub const TAG_LEN: usize = 16;

/// How many counters behind the newest one the [`ReplayWindow`] remembers.
/// 64 packets x 5 ms = 320 ms of reordering tolerance.
pub const REPLAY_WINDOW: u64 = 64;

/// Largest plaintext snow accepts (Noise messages are at most 65535 bytes).
const MAX_PLAINTEXT: usize = 65535 - TAG_LEN;

/// Encrypts outgoing and decrypts incoming packets of one session.
pub struct Transport {
    state: StatelessTransportState,
    send_counter: AtomicU64,
    remote: PublicKey,
}

impl Transport {
    pub(crate) fn new(state: StatelessTransportState, remote: PublicKey) -> Self {
        Transport {
            state,
            send_counter: AtomicU64::new(0),
            remote,
        }
    }

    /// The peer's static public key (the one the KK handshake verified).
    pub fn remote_static(&self) -> &PublicKey {
        &self.remote
    }

    /// Hands out the next unused send counter: 0, 1, 2, ... Never repeats.
    /// Put the result in the packet header *and* pass it to [`Transport::seal`].
    pub fn next_send_counter(&self) -> Result<u64, CryptoError> {
        // u64::MAX is reserved by Noise, so the last usable value is MAX - 1.
        self.send_counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                (c < u64::MAX).then(|| c + 1)
            })
            .map_err(|_| CryptoError::CounterExhausted)
    }

    /// Encrypts `plaintext` into `out` (needs `plaintext.len() + TAG_LEN`
    /// bytes); returns the ciphertext length.
    ///
    /// `counter` **must** come from [`Transport::next_send_counter`] and be
    /// used only once. Prefer [`Transport::seal_next`], which does both.
    pub fn seal(
        &self,
        counter: u64,
        plaintext: &[u8],
        out: &mut [u8],
    ) -> Result<usize, CryptoError> {
        if plaintext.len() > MAX_PLAINTEXT {
            return Err(CryptoError::Malformed);
        }
        if out.len() < plaintext.len() + TAG_LEN {
            return Err(CryptoError::BufferTooSmall);
        }
        if counter == u64::MAX {
            return Err(CryptoError::CounterExhausted);
        }
        self.state
            .write_message(counter, plaintext, out)
            .map_err(|_| CryptoError::CounterExhausted)
    }

    /// Takes the next counter and encrypts with it. Returns
    /// `(counter, ciphertext_len)`; write `counter` into the packet header.
    pub fn seal_next(&self, plaintext: &[u8], out: &mut [u8]) -> Result<(u64, usize), CryptoError> {
        if out.len() < plaintext.len() + TAG_LEN {
            // Check first so a too-small buffer doesn't burn a counter.
            return Err(CryptoError::BufferTooSmall);
        }
        let counter = self.next_send_counter()?;
        let n = self.seal(counter, plaintext, out)?;
        Ok((counter, n))
    }

    /// Decrypts and authenticates `ciphertext` (tag included) that arrived
    /// with header counter `counter`; writes the plaintext into `out`
    /// (needs `ciphertext.len() - TAG_LEN` bytes) and returns its length.
    ///
    /// This does **not** check for replays; use [`Transport::open_checked`]
    /// on the receive path.
    pub fn open(
        &self,
        counter: u64,
        ciphertext: &[u8],
        out: &mut [u8],
    ) -> Result<usize, CryptoError> {
        if ciphertext.len() < TAG_LEN || ciphertext.len() > MAX_PLAINTEXT + TAG_LEN {
            return Err(CryptoError::Malformed);
        }
        if out.len() < ciphertext.len() - TAG_LEN {
            return Err(CryptoError::BufferTooSmall);
        }
        self.state
            .read_message(counter, ciphertext, out)
            .map_err(|_| CryptoError::Decrypt)
    }

    /// The receive path in one call: replay check, decrypt, then (only if the
    /// packet was authentic) record the counter in `window`.
    ///
    /// The order matters: a forged packet must never be able to move the
    /// window forward, or an attacker could make us drop real packets.
    pub fn open_checked(
        &self,
        window: &mut ReplayWindow,
        counter: u64,
        ciphertext: &[u8],
        out: &mut [u8],
    ) -> Result<usize, CryptoError> {
        window.check(counter)?;
        let n = self.open(counter, ciphertext, out)?;
        window.mark(counter);
        Ok(n)
    }
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport")
            .field("send_counter", &self.send_counter.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Sliding-window replay protection (like IPsec/WireGuard).
///
/// Remembers the highest counter seen and, in a 64-bit bitmap, which of the
/// 63 counters below it were seen too. A counter is accepted if it is newer
/// than everything so far, or within the window and not seen before.
///
/// One window per session per receive direction; create a fresh one for every
/// new [`Transport`]. Allocation-free.
#[derive(Debug, Clone, Default)]
pub struct ReplayWindow {
    /// Highest accepted counter, `None` before the first packet.
    highest: Option<u64>,
    /// Bit `i` set = counter `highest - i` was accepted.
    seen: u64,
}

impl ReplayWindow {
    pub fn new() -> Self {
        Self::default()
    }

    /// Would `counter` be accepted? Does not change the window.
    pub fn check(&self, counter: u64) -> Result<(), CryptoError> {
        let Some(highest) = self.highest else {
            return Ok(());
        };
        if counter > highest {
            return Ok(());
        }
        let offset = highest - counter;
        if offset >= REPLAY_WINDOW {
            Err(CryptoError::TooOld)
        } else if self.seen & (1 << offset) != 0 {
            Err(CryptoError::Replayed)
        } else {
            Ok(())
        }
    }

    /// Records `counter` as received. Call only after the packet decrypted
    /// successfully (see [`Transport::open_checked`]).
    pub fn mark(&mut self, counter: u64) {
        match self.highest {
            None => {
                self.highest = Some(counter);
                self.seen = 1;
            }
            Some(highest) if counter > highest => {
                let shift = counter - highest;
                self.seen = if shift >= REPLAY_WINDOW {
                    0
                } else {
                    self.seen << shift
                };
                self.seen |= 1;
                self.highest = Some(counter);
            }
            Some(highest) => {
                let offset = highest - counter;
                if offset < REPLAY_WINDOW {
                    self.seen |= 1 << offset;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::handshake::tests::session;
    use crate::crypto::Identity;

    const AUDIO: usize = crate::protocol::AUDIO_PAYLOAD_LEN;

    fn audio(seed: u8) -> [u8; AUDIO] {
        let mut p = [0u8; AUDIO];
        for (i, b) in p.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(seed);
        }
        p
    }

    fn pair() -> (Transport, Transport) {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        session(&a, &b)
    }

    #[test]
    fn transport_is_send_sync() {
        fn check<T: Send + Sync>() {}
        check::<Transport>();
    }

    #[test]
    fn roundtrip_both_directions() {
        assert_eq!(AUDIO, 2 + crate::protocol::FRAME_BYTES);
        let (i, r) = pair();
        let mut ct = [0u8; AUDIO + TAG_LEN];
        let mut pt = [0u8; AUDIO];

        for k in 0..10u8 {
            // initiator -> responder
            let (c, n) = i.seal_next(&audio(k), &mut ct).unwrap();
            assert_eq!(c, k as u64, "counters start at 0 and count up");
            assert_eq!(n, AUDIO + TAG_LEN);
            assert_eq!(r.open(c, &ct[..n], &mut pt).unwrap(), AUDIO);
            assert_eq!(pt, audio(k));
            // responder -> initiator
            let (c, n) = r.seal_next(&audio(k + 100), &mut ct).unwrap();
            assert_eq!(c, k as u64);
            assert_eq!(i.open(c, &ct[..n], &mut pt).unwrap(), AUDIO);
            assert_eq!(pt, audio(k + 100));
        }
    }

    #[test]
    fn directions_use_different_keys() {
        // Same counter, same plaintext, opposite directions: different bytes,
        // and a packet can't be reflected back to its sender.
        let (i, r) = pair();
        let mut c1 = [0u8; AUDIO + TAG_LEN];
        let mut c2 = [0u8; AUDIO + TAG_LEN];
        i.seal(0, &audio(1), &mut c1).unwrap();
        r.seal(0, &audio(1), &mut c2).unwrap();
        assert_ne!(c1, c2);
        let mut pt = [0u8; AUDIO];
        assert_eq!(i.open(0, &c1, &mut pt), Err(CryptoError::Decrypt));
    }

    #[test]
    fn tampering_is_rejected() {
        let (i, r) = pair();
        let mut ct = [0u8; AUDIO + TAG_LEN];
        let mut pt = [0u8; AUDIO];
        let (c, n) = i.seal_next(&audio(3), &mut ct).unwrap();
        // Flip one bit at a time, everywhere (payload and tag).
        for pos in 0..n {
            let mut bad = ct;
            bad[pos] ^= 0x01;
            assert_eq!(
                r.open(c, &bad[..n], &mut pt),
                Err(CryptoError::Decrypt),
                "byte {pos}"
            );
        }
        // Wrong counter (header tampered) fails too.
        assert_eq!(r.open(c + 1, &ct[..n], &mut pt), Err(CryptoError::Decrypt));
        // Truncated.
        assert_eq!(r.open(c, &ct[..n - 1], &mut pt), Err(CryptoError::Decrypt));
        assert_eq!(
            r.open(c, &ct[..TAG_LEN - 1], &mut pt),
            Err(CryptoError::Malformed)
        );
        assert_eq!(r.open(c, &[], &mut pt), Err(CryptoError::Malformed));
        assert_eq!(
            r.open(u64::MAX, &ct[..n], &mut pt),
            Err(CryptoError::Decrypt)
        );
        // The original still opens.
        assert_eq!(r.open(c, &ct[..n], &mut pt), Ok(AUDIO));
    }

    #[test]
    fn buffer_checks() {
        let (i, r) = pair();
        let mut small = [0u8; AUDIO];
        assert_eq!(
            i.seal_next(&audio(0), &mut small),
            Err(CryptoError::BufferTooSmall)
        );
        // A refused seal does not burn a counter.
        assert_eq!(i.next_send_counter(), Ok(0));
        let mut ct = [0u8; AUDIO + TAG_LEN];
        let (c, n) = i.seal_next(&audio(0), &mut ct).unwrap();
        assert_eq!(
            r.open(c, &ct[..n], &mut small[..AUDIO - 1]),
            Err(CryptoError::BufferTooSmall)
        );
        assert_eq!(
            i.seal(u64::MAX, &audio(0), &mut ct),
            Err(CryptoError::CounterExhausted)
        );
        // Empty plaintext is fine (e.g. a bare keepalive).
        let (c, n) = i.seal_next(&[], &mut ct).unwrap();
        assert_eq!(n, TAG_LEN);
        assert_eq!(r.open(c, &ct[..n], &mut []), Ok(0));
    }

    #[test]
    fn send_counter_exhaustion() {
        let (i, _r) = pair();
        i.send_counter.store(u64::MAX - 1, Ordering::Relaxed);
        assert_eq!(i.next_send_counter(), Ok(u64::MAX - 1));
        assert_eq!(i.next_send_counter(), Err(CryptoError::CounterExhausted));
        assert_eq!(i.next_send_counter(), Err(CryptoError::CounterExhausted));
    }

    #[test]
    fn consecutive_sessions_use_different_keys() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let (i1, r1) = session(&a, &b);
        let (i2, r2) = session(&a, &b);
        let mut c1 = [0u8; AUDIO + TAG_LEN];
        let mut c2 = [0u8; AUDIO + TAG_LEN];
        let (n1, n2) = (
            i1.seal_next(&audio(9), &mut c1).unwrap(),
            i2.seal_next(&audio(9), &mut c2).unwrap(),
        );
        assert_eq!(n1.0, 0);
        assert_eq!(n2.0, 0);
        assert_ne!(
            c1, c2,
            "same counter + plaintext must differ across sessions"
        );
        // Packets of one session don't open in the other.
        let mut pt = [0u8; AUDIO];
        assert_eq!(r2.open(0, &c1, &mut pt), Err(CryptoError::Decrypt));
        assert_eq!(r1.open(0, &c2, &mut pt), Err(CryptoError::Decrypt));
        assert_eq!(r1.open(0, &c1, &mut pt), Ok(AUDIO));
    }

    #[test]
    fn replay_is_rejected() {
        let (i, r) = pair();
        let mut w = ReplayWindow::new();
        let mut ct = [0u8; AUDIO + TAG_LEN];
        let mut pt = [0u8; AUDIO];
        let (c, n) = i.seal_next(&audio(1), &mut ct).unwrap();
        assert_eq!(r.open_checked(&mut w, c, &ct[..n], &mut pt), Ok(AUDIO));
        assert_eq!(
            r.open_checked(&mut w, c, &ct[..n], &mut pt),
            Err(CryptoError::Replayed)
        );
    }

    #[test]
    fn reordering_within_window_is_accepted() {
        let (i, r) = pair();
        let mut w = ReplayWindow::new();
        let mut pt = [0u8; AUDIO];
        let packets: Vec<(u64, Vec<u8>)> = (0..80u8)
            .map(|k| {
                let mut ct = vec![0u8; AUDIO + TAG_LEN];
                let (c, _) = i.seal_next(&audio(k), &mut ct).unwrap();
                (c, ct)
            })
            .collect();
        // Deliver 10 first, then 0..10 out of order (all within 64), then rest.
        let mut order: Vec<usize> = vec![10];
        order.extend([3, 0, 9, 1, 8, 2, 7, 4, 6, 5]);
        order.extend(11..80);
        for &idx in &order {
            let (c, ct) = &packets[idx];
            assert_eq!(
                r.open_checked(&mut w, *c, ct, &mut pt),
                Ok(AUDIO),
                "packet {idx}"
            );
            assert_eq!(pt, audio(idx as u8));
        }
        // Everything is now a replay or too old.
        for (idx, (c, ct)) in packets.iter().enumerate() {
            let err = r.open_checked(&mut w, *c, ct, &mut pt).unwrap_err();
            let expect = if idx as u64 + REPLAY_WINDOW <= 79 {
                CryptoError::TooOld
            } else {
                CryptoError::Replayed
            };
            assert_eq!(err, expect, "packet {idx}");
        }
    }

    #[test]
    fn outside_window_is_rejected() {
        let (i, r) = pair();
        let mut w = ReplayWindow::new();
        let mut pt = [0u8; AUDIO];
        let mut old = vec![0u8; AUDIO + TAG_LEN];
        let (c0, _) = i.seal_next(&audio(0), &mut old).unwrap();
        assert_eq!(c0, 0);
        // Skip ahead: counter 64 is exactly one past the window for 0.
        i.send_counter.store(REPLAY_WINDOW, Ordering::Relaxed);
        let mut ct = [0u8; AUDIO + TAG_LEN];
        let (c, n) = i.seal_next(&audio(1), &mut ct).unwrap();
        assert_eq!(r.open_checked(&mut w, c, &ct[..n], &mut pt), Ok(AUDIO));
        assert_eq!(
            r.open_checked(&mut w, c0, &old, &mut pt),
            Err(CryptoError::TooOld)
        );
    }

    #[test]
    fn forged_packet_does_not_move_window() {
        let (i, r) = pair();
        let mut w = ReplayWindow::new();
        let mut pt = [0u8; AUDIO];
        let mut ct = [0u8; AUDIO + TAG_LEN];
        let (c, n) = i.seal_next(&audio(1), &mut ct).unwrap();
        // Attacker sends garbage with a huge counter.
        let garbage = [0u8; AUDIO + TAG_LEN];
        assert_eq!(
            r.open_checked(&mut w, 1_000_000, &garbage, &mut pt),
            Err(CryptoError::Decrypt)
        );
        // The real packet 0 is still accepted.
        assert_eq!(r.open_checked(&mut w, c, &ct[..n], &mut pt), Ok(AUDIO));
    }

    #[test]
    fn window_unit_behaviour() {
        let mut w = ReplayWindow::new();
        assert_eq!(w.check(5), Ok(()));
        w.mark(5);
        assert_eq!(w.check(5), Err(CryptoError::Replayed));
        assert_eq!(w.check(4), Ok(()));
        assert_eq!(w.check(0), Ok(()), "0 is within 64 of 5");
        w.mark(100);
        assert_eq!(w.check(5), Err(CryptoError::TooOld));
        assert_eq!(w.check(36), Err(CryptoError::TooOld), "100 - 36 = 64");
        assert_eq!(w.check(37), Ok(()));
        w.mark(37);
        assert_eq!(w.check(37), Err(CryptoError::Replayed));
        // Big jump clears the bitmap entirely.
        w.mark(10_000);
        assert_eq!(w.check(9_999), Ok(()));
        assert_eq!(w.check(10_000), Err(CryptoError::Replayed));
        assert_eq!(w.check(10_000 - 63), Ok(()));
        assert_eq!(w.check(10_000 - 64), Err(CryptoError::TooOld));
        // Counter 0 as very first packet, and a max-ish counter, don't panic.
        let mut w = ReplayWindow::new();
        w.mark(0);
        assert_eq!(w.check(0), Err(CryptoError::Replayed));
        w.mark(u64::MAX - 1);
        assert_eq!(w.check(0), Err(CryptoError::TooOld));
    }
}
