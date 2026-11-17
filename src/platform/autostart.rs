//! "Starten met Windows" (D12, M8) via the per-user Run key:
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `LocalVoice`
//! = `"<path to exe>" --tray`. HKCU needs no admin rights.
//! See <https://learn.microsoft.com/windows/win32/setupapi/run-and-runonce-registry-keys>.
//!
//! The value-formatting logic is portable (and unit tested everywhere); the
//! registry access is Windows-only.

use std::path::Path;

/// Subkey of HKEY_CURRENT_USER.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Value name under [`RUN_KEY`].
pub const VALUE_NAME: &str = "LocalVoice";
/// Command-line flag the Run entry passes: start minimised to the tray,
/// without showing a window.
pub const TRAY_FLAG: &str = "--tray";

/// The Run-key command line for `exe`: the path is always quoted (it may
/// contain spaces, e.g. `C:\Users\Jan de Vries\Downloads`), followed by
/// [`TRAY_FLAG`]. Paths cannot contain `"` on Windows, so no escaping needed.
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\" {TRAY_FLAG}", exe.display())
}

/// Whether a stored Run value starts our `exe` (case-insensitive like NTFS
/// paths; tolerant of a missing flag or extra whitespace). Used to detect a
/// stale entry after the portable exe was moved.
pub fn command_matches(stored: &str, exe: &Path) -> bool {
    let stored = stored.trim();
    let path = if let Some(rest) = stored.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else {
        stored.split_whitespace().next().unwrap_or("")
    };
    path.eq_ignore_ascii_case(&exe.display().to_string())
}

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::{Error, Result, HSTRING};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, E_FAIL, WIN32_ERROR};
    use windows::Win32::System::Registry::{
        RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
    };

    fn check(e: WIN32_ERROR) -> Result<()> {
        if e.is_ok() {
            Ok(())
        } else {
            Err(Error::from(e.to_hresult()))
        }
    }

    fn current_exe() -> Result<std::path::PathBuf> {
        std::env::current_exe().map_err(|e| Error::new(E_FAIL, e.to_string()))
    }

    pub(super) fn write_value(name: &str, command: &str) -> Result<()> {
        // REG_SZ data: UTF-16 including the terminating NUL, size in bytes.
        let data: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
        unsafe {
            check(RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(RUN_KEY),
                &HSTRING::from(name),
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as u32,
            ))
        }
    }

    /// Reads the value; `Ok(None)` when it does not exist.
    pub(super) fn read_value(name: &str) -> Result<Option<String>> {
        let key = HSTRING::from(RUN_KEY);
        let name = HSTRING::from(name);
        let mut buf = vec![0u16; 512];
        loop {
            let mut bytes = (buf.len() * 2) as u32;
            let r = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    &key,
                    &name,
                    RRF_RT_REG_SZ,
                    None,
                    Some(buf.as_mut_ptr().cast()),
                    Some(&mut bytes),
                )
            };
            if r == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if r == ERROR_MORE_DATA {
                buf.resize(bytes as usize / 2 + 1, 0);
                continue;
            }
            check(r)?;
            // RRF_RT_REG_SZ guarantees NUL termination within `bytes`.
            let len = (bytes as usize / 2).min(buf.len());
            let s = &buf[..len];
            let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
            return Ok(Some(String::from_utf16_lossy(&s[..end])));
        }
    }

    pub(super) fn delete_value(name: &str) -> Result<()> {
        let r = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(RUN_KEY),
                &HSTRING::from(name),
            )
        };
        if r == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        check(r)
    }

    /// Adds/overwrites the Run entry for the current exe.
    pub fn enable() -> Result<()> {
        write_value(VALUE_NAME, &run_command(&current_exe()?))
    }

    /// Removes the Run entry (no error if it was not there).
    pub fn disable() -> Result<()> {
        delete_value(VALUE_NAME)
    }

    /// True when a Run entry named `LocalVoice` exists (whatever it points to;
    /// see [`refresh`] for a moved exe). Use this for the checkbox state.
    pub fn is_enabled() -> Result<bool> {
        Ok(read_value(VALUE_NAME)?.is_some())
    }

    /// If autostart is enabled but points to another path (the portable exe
    /// was moved or renamed), rewrite it for the current exe. Call once at
    /// startup. Returns whether the value was rewritten.
    pub fn refresh() -> Result<bool> {
        let exe = current_exe()?;
        match read_value(VALUE_NAME)? {
            Some(stored) if !command_matches(&stored, &exe) => {
                write_value(VALUE_NAME, &run_command(&exe))?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn run_command_quotes_path_and_adds_flag() {
        let exe = PathBuf::from(r"C:\Users\Jan de Vries\Downloads\LocalVoice.exe");
        assert_eq!(
            run_command(&exe),
            r#""C:\Users\Jan de Vries\Downloads\LocalVoice.exe" --tray"#
        );
    }

    #[test]
    fn command_matching() {
        let exe = PathBuf::from(r"C:\Tools\LocalVoice.exe");
        assert!(command_matches(&run_command(&exe), &exe));
        assert!(command_matches(r#""c:\tools\localvoice.EXE""#, &exe));
        assert!(command_matches(r"C:\Tools\LocalVoice.exe --tray", &exe));
        assert!(!command_matches(
            r#""C:\Old place\LocalVoice.exe" --tray"#,
            &exe
        ));
        assert!(!command_matches("", &exe));
    }

    /// Touches the real HKCU Run key, with a test-only value name.
    #[cfg(windows)]
    #[test]
    fn registry_round_trip() {
        const NAME: &str = "LocalVoice-unittest";
        let cmd = run_command(&PathBuf::from(r"C:\x y\LocalVoice.exe"));
        imp::write_value(NAME, &cmd).unwrap();
        assert_eq!(imp::read_value(NAME).unwrap().as_deref(), Some(&*cmd));
        imp::delete_value(NAME).unwrap();
        assert_eq!(imp::read_value(NAME).unwrap(), None);
        // Deleting twice is fine.
        imp::delete_value(NAME).unwrap();
    }
}
