//! Persistence of the identity's private key.
//!
//! [`KeyStore`] is deliberately tiny: "give me the bytes" / "keep these
//! bytes". Where the file lives (`%APPDATA%\LocalVoice\identity.key`) is the
//! caller's business.
//!
//! * [`FileKeyStore`] stores the bytes as-is. Portable; used by tests and the
//!   headless harness.
//! * `DpapiKeyStore` (Windows only) encrypts the bytes with DPAPI first, so
//!   the file is useless when copied to another machine or Windows account.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

/// Somewhere a secret blob can be kept between runs.
pub trait KeyStore {
    /// Returns the stored secret, or `Ok(None)` if nothing was stored yet.
    /// The returned buffer is wiped when dropped.
    fn load(&self) -> io::Result<Option<Zeroizing<Vec<u8>>>>;
    /// Replaces the stored secret.
    fn save(&self, secret: &[u8]) -> io::Result<()>;
}

/// Stores the secret unencrypted in a file. On Unix the file is created with
/// mode 0600; on Windows prefer `DpapiKeyStore`.
#[derive(Debug, Clone)]
pub struct FileKeyStore {
    path: PathBuf,
}

impl FileKeyStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        FileKeyStore { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl KeyStore for FileKeyStore {
    fn load(&self) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Writes to a temporary file first and then renames it over the real
    /// one, so a crash halfway never leaves a truncated key behind.
    fn save(&self, secret: &[u8]) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)?;
            }
        }
        let mut tmp_name = self.path.as_os_str().to_owned();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);

        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(secret)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &self.path)
    }
}

/// Stores the secret in a file, encrypted with Windows DPAPI
/// (`CryptProtectData`), bound to the current Windows user.
#[cfg(windows)]
#[derive(Debug, Clone)]
pub struct DpapiKeyStore {
    file: FileKeyStore,
}

#[cfg(windows)]
impl DpapiKeyStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        DpapiKeyStore {
            file: FileKeyStore::new(path),
        }
    }

    pub fn path(&self) -> &Path {
        self.file.path()
    }
}

#[cfg(windows)]
impl KeyStore for DpapiKeyStore {
    fn load(&self) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        match self.file.load()? {
            Some(blob) => dpapi::unprotect(&blob).map(Some),
            None => Ok(None),
        }
    }

    fn save(&self, secret: &[u8]) -> io::Result<()> {
        let blob = dpapi::protect(secret)?;
        self.file.save(&blob)
    }
}

#[cfg(windows)]
mod dpapi {
    //! Thin safe wrappers around `CryptProtectData` / `CryptUnprotectData`.

    use std::io;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    use zeroize::{Zeroize, Zeroizing};

    /// Extra "password" mixed into DPAPI, so other programs running as the
    /// same user cannot unprotect the blob by accident (it is not a secret).
    const ENTROPY: &[u8] = b"LocalVoice identity key v1";

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            // DPAPI only reads input blobs; the API is just not const-correct.
            pbData: data.as_ptr() as *mut u8,
        }
    }

    /// Copies a DPAPI-allocated output blob into a Vec and frees it.
    /// When `wipe` is set the DPAPI buffer is zeroed before it is freed.
    ///
    /// # Safety
    /// `out` must have been filled by a successful DPAPI call.
    unsafe fn take(out: CRYPT_INTEGER_BLOB, wipe: bool) -> Vec<u8> {
        if out.pbData.is_null() {
            return Vec::new();
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize) };
        let v = slice.to_vec();
        if wipe {
            slice.zeroize();
        }
        unsafe {
            LocalFree(Some(HLOCAL(out.pbData.cast())));
        }
        v
    }

    pub fn protect(secret: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(secret);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: all pointers refer to live buffers for the duration of the
        // call; `out` is owned by us afterwards and freed in `take`.
        unsafe {
            CryptProtectData(
                &input,
                PCWSTR::null(),
                Some(&entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
            .map_err(io::Error::other)?;
            Ok(take(out, false))
        }
    }

    pub fn unprotect(protected: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        let input = blob(protected);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as in `protect`.
        unsafe {
            CryptUnprotectData(
                &input,
                None,
                Some(&entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(Zeroizing::new(take(out, true)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "localvoice-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        p
    }

    #[test]
    fn file_keystore_roundtrip() {
        let dir = temp_path("ks");
        let store = FileKeyStore::new(dir.join("sub").join("identity.key"));
        assert!(store.load().unwrap().is_none(), "empty store loads None");

        store.save(b"first secret").unwrap();
        assert_eq!(&store.load().unwrap().unwrap()[..], b"first secret");

        store.save(b"second").unwrap();
        assert_eq!(&store.load().unwrap().unwrap()[..], b"second");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn identity_load_or_generate_is_stable() {
        use crate::crypto::Identity;
        let dir = temp_path("id");
        let store = FileKeyStore::new(dir.join("identity.key"));
        let a = Identity::load_or_generate(&store).unwrap();
        let b = Identity::load_or_generate(&store).unwrap();
        assert_eq!(a.public_key(), b.public_key());

        // A corrupt file is an error, never a silent new identity.
        store.save(b"garbage").unwrap();
        let err = Identity::load_or_generate(&store).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_keystore_roundtrip() {
        let dir = temp_path("dpapi");
        let store = DpapiKeyStore::new(dir.join("identity.key"));
        assert!(store.load().unwrap().is_none());
        store.save(b"top secret key bytes").unwrap();
        // The file on disk must not contain the plaintext.
        let raw = fs::read(store.path()).unwrap();
        assert!(!raw.windows(b"top secret".len()).any(|w| w == b"top secret"));
        assert_eq!(&store.load().unwrap().unwrap()[..], b"top secret key bytes");
        fs::remove_dir_all(&dir).unwrap();
    }
}
