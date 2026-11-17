//! The long-term identity of one LocalVoice install: a static X25519 keypair.
//!
//! The private key never leaves this machine (it is stored via a
//! [`KeyStore`]). The public key is what the paired peer remembers, and its
//! short [`fingerprint`] is what discovery beacons carry.

use std::fmt;
use std::io;

use blake2::{Blake2s256, Digest};
use zeroize::Zeroizing;

use super::keystore::KeyStore;
use super::CryptoError;

/// Length of X25519 private and public keys.
pub const KEY_LEN: usize = 32;

/// An X25519 public key.
pub type PublicKey = [u8; KEY_LEN];

/// Short identifier of a public key, sent in plaintext discovery beacons.
pub type Fingerprint = [u8; 8];

/// First 8 bytes of BLAKE2s-256(public key).
///
/// 64 bits is plenty to tell "my paired peer" apart from other LocalVoice
/// installs on the same LAN. It is *not* an authentication: anybody can copy
/// a fingerprint into a beacon. Authentication happens in the KK handshake.
pub fn fingerprint(public: &PublicKey) -> Fingerprint {
    let digest = Blake2s256::digest(public);
    let mut fp = [0u8; 8];
    fp.copy_from_slice(&digest[..8]);
    fp
}

/// Static X25519 keypair. The private half is wiped from memory on drop.
pub struct Identity {
    private: Zeroizing<[u8; KEY_LEN]>,
    public: PublicKey,
}

impl Identity {
    /// Creates a brand-new random identity (done once per install).
    pub fn generate() -> Result<Self, CryptoError> {
        let mut private = Zeroizing::new([0u8; KEY_LEN]);
        getrandom::getrandom(&mut private[..]).map_err(|_| CryptoError::Rng)?;
        Ok(Self::from_private(private))
    }

    /// Restores an identity from the 32 private-key bytes produced by
    /// [`Identity::to_bytes`]. The public key is recomputed, not stored.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        let arr: [u8; KEY_LEN] = bytes.try_into().map_err(|_| CryptoError::Malformed)?;
        Ok(Self::from_private(Zeroizing::new(arr)))
    }

    fn from_private(private: Zeroizing<[u8; KEY_LEN]>) -> Self {
        // public = private * basepoint. `x25519` applies the standard
        // "clamping" to the scalar, exactly as snow does internally.
        let public = x25519_dalek::x25519(*private, x25519_dalek::X25519_BASEPOINT_BYTES);
        Identity { private, public }
    }

    /// The private key bytes, for persisting via a [`KeyStore`]. The returned
    /// buffer is wiped when dropped.
    pub fn to_bytes(&self) -> Zeroizing<[u8; KEY_LEN]> {
        self.private.clone()
    }

    pub fn public_key(&self) -> &PublicKey {
        &self.public
    }

    /// See [`fingerprint`].
    pub fn fingerprint(&self) -> Fingerprint {
        fingerprint(&self.public)
    }

    /// Private key for building snow handshakes. Crate-internal on purpose.
    pub(crate) fn private_key(&self) -> &[u8; KEY_LEN] {
        &self.private
    }

    /// Loads the identity from `store`, or generates and saves a new one if
    /// the store is empty.
    ///
    /// A store that holds something unreadable is an *error*, not a reason to
    /// silently create a new identity: that would quietly break the pairing.
    pub fn load_or_generate(store: &dyn KeyStore) -> io::Result<Self> {
        if let Some(bytes) = store.load()? {
            return Identity::from_bytes(&bytes).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "stored identity key is corrupt")
            });
        }
        let id = Identity::generate().map_err(io::Error::other)?;
        store.save(&id.to_bytes()[..])?;
        Ok(id)
    }
}

impl fmt::Debug for Identity {
    /// Never prints the private key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_roundtrip_gives_same_public_key() {
        let a = Identity::generate().unwrap();
        let b = Identity::from_bytes(&a.to_bytes()[..]).unwrap();
        assert_eq!(a.public_key(), b.public_key());
        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn generated_identities_differ() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        assert_ne!(a.public_key(), b.public_key());
        assert_ne!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn from_bytes_rejects_wrong_length() {
        assert_eq!(
            Identity::from_bytes(&[0u8; 31]).unwrap_err(),
            CryptoError::Malformed
        );
        assert_eq!(
            Identity::from_bytes(&[0u8; 33]).unwrap_err(),
            CryptoError::Malformed
        );
    }

    #[test]
    fn public_key_matches_rfc7748_vector() {
        // RFC 7748 section 6.1, Alice's keypair.
        let private = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let public = hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
        let id = Identity::from_bytes(&private).unwrap();
        assert_eq!(&id.public_key()[..], &public[..]);
    }

    #[test]
    fn debug_does_not_leak_private_key() {
        let id = Identity::from_bytes(&[0xAB; 32]).unwrap();
        let s = format!("{id:?}");
        assert!(s.contains("fingerprint"), "{s}");
        assert!(!s.contains("171, 171, 171"), "{s}");
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
