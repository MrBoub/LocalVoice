//! Firewall helper (spec "Firewall", D17, M7).
//!
//! * [`add_firewall_rule_elevated`] runs
//!   `netsh advfirewall firewall add rule name="LocalVoice" dir=in action=allow protocol=UDP localport=47820 profile=any`
//!   elevated through UAC (`ShellExecuteExW`, verb `runas`) and waits for it.
//! * [`firewall_rule_exists`] is a non-elevated `netsh ... show rule` check, so
//!   the button is not offered (and no duplicate rule added) when the rule is
//!   already there.
//! * [`network_profile_is_public`] is a best-effort check via `INetworkListManager`,
//!   to word the tray notice ("netwerkprofiel 'Openbaar'").
//!
//! The rule is bound to the port, not to the exe path, so it survives moving
//! the portable exe.

use crate::protocol::PORT;

/// Firewall rule name (also used by `show rule`).
pub const RULE_NAME: &str = "LocalVoice";

/// Arguments for `netsh.exe` that add the inbound UDP rule (spec text).
pub fn netsh_add_rule_args() -> String {
    format!(
        "advfirewall firewall add rule name=\"{RULE_NAME}\" dir=in action=allow protocol=UDP \
         localport={PORT} profile=any"
    )
}

/// Arguments for `netsh.exe` that list our rule (exit code 0 iff it exists).
pub fn netsh_show_rule_args() -> [String; 5] {
    [
        "advfirewall".into(),
        "firewall".into(),
        "show".into(),
        "rule".into(),
        format!("name={RULE_NAME}"),
    ]
}

/// Result of [`add_firewall_rule_elevated`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirewallOutcome {
    /// netsh ran elevated and exited with code 0.
    Added,
    /// The user clicked "Nee" in the UAC prompt.
    Cancelled,
    /// Anything else (netsh failed, timed out, could not start, ...).
    Failed(String),
}

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;

    use windows::core::{w, Result, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, HWND, RPC_E_CHANGED_MODE, WAIT_OBJECT_0,
    };
    use windows::Win32::Networking::NetworkListManager::{
        INetworkListManager, NetworkListManager, NLM_ENUM_NETWORK_CONNECTED,
        NLM_NETWORK_CATEGORY_PUBLIC,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT,
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, WaitForSingleObject, CREATE_NO_WINDOW,
    };
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
        SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    /// How long netsh may take once the user approved UAC.
    const NETSH_TIMEOUT_MS: u32 = 30_000;

    /// Initialises COM for this call if the thread has none yet; tolerates an
    /// existing apartment of the other kind (RPC_E_CHANGED_MODE).
    struct ComScope(bool);

    impl ComScope {
        fn new(mode: COINIT) -> Self {
            let hr = unsafe { CoInitializeEx(None, mode) };
            debug_assert!(hr.is_ok() || hr == RPC_E_CHANGED_MODE);
            ComScope(hr.is_ok()) // S_OK and S_FALSE both need a matching uninit
        }
    }

    impl Drop for ComScope {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    /// `%SystemRoot%\System32\netsh.exe`, by absolute path so an elevated
    /// launch can never pick up a planted `netsh.exe` from the search path.
    fn netsh_path() -> PathBuf {
        let mut buf = [0u16; 260];
        let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        let dir = if n > 0 && n < buf.len() {
            String::from_utf16_lossy(&buf[..n])
        } else {
            r"C:\Windows\System32".to_string()
        };
        PathBuf::from(dir).join("netsh.exe")
    }

    /// Shows the UAC prompt and runs netsh elevated to add the rule. Blocks
    /// until the user answered UAC and netsh finished (max ~30 s after
    /// consent), so call it from a worker thread, not the tray message loop.
    /// `owner` (the tray's hidden window) keeps the UAC prompt in front.
    ///
    /// See <https://learn.microsoft.com/windows/win32/api/shellapi/nf-shellapi-shellexecuteexw>
    /// (COM must be initialised; we do STA here if the thread has none).
    pub fn add_firewall_rule_elevated(owner: Option<HWND>) -> FirewallOutcome {
        let _com = ComScope::new(COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let file = HSTRING::from(netsh_path().as_os_str());
        let params = HSTRING::from(netsh_add_rule_args());
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            hwnd: owner.unwrap_or_default(),
            lpVerb: w!("runas"),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
            return if e.code() == ERROR_CANCELLED.to_hresult() {
                FirewallOutcome::Cancelled
            } else {
                FirewallOutcome::Failed(format!("starten van netsh mislukt: {e}"))
            };
        }
        let process = info.hProcess;
        if process.is_invalid() {
            // Should not happen with SEE_MASK_NOCLOSEPROCESS for an .exe.
            return FirewallOutcome::Failed("geen proceshandle van netsh".into());
        }
        let outcome = unsafe {
            if WaitForSingleObject(process, NETSH_TIMEOUT_MS) != WAIT_OBJECT_0 {
                FirewallOutcome::Failed("netsh reageert niet".into())
            } else {
                let mut code = 0u32;
                match GetExitCodeProcess(process, &mut code) {
                    Ok(()) if code == 0 => FirewallOutcome::Added,
                    Ok(()) => FirewallOutcome::Failed(format!("netsh gaf foutcode {code}")),
                    Err(e) => FirewallOutcome::Failed(e.to_string()),
                }
            }
        };
        unsafe {
            let _ = CloseHandle(process);
        }
        outcome
    }

    /// Whether a firewall rule named `LocalVoice` exists (any direction or
    /// state). `None` when netsh could not be run. No elevation needed.
    pub fn firewall_rule_exists() -> Option<bool> {
        std::process::Command::new(netsh_path())
            .args(netsh_show_rule_args())
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .ok()
            .map(|o| o.status.success())
    }

    /// True when at least one *connected* network has the category Public
    /// ("Openbaar"), where Windows' default inbound policy blocks us.
    /// See <https://learn.microsoft.com/windows/win32/api/netlistmgr/nn-netlistmgr-inetworklistmanager>.
    pub fn network_profile_is_public() -> Result<bool> {
        let _com = ComScope::new(COINIT_MULTITHREADED);
        unsafe {
            let nlm: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)?;
            let networks = nlm.GetNetworks(NLM_ENUM_NETWORK_CONNECTED)?;
            loop {
                let mut slot = [None];
                let mut fetched = 0u32;
                // Returns S_FALSE (still Ok) with fetched == 0 at the end.
                networks.Next(&mut slot, Some(&mut fetched))?;
                let Some(net) = slot[0].take().filter(|_| fetched == 1) else {
                    return Ok(false);
                };
                if net.GetCategory()? == NLM_NETWORK_CATEGORY_PUBLIC {
                    return Ok(true);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_rule_args_match_spec() {
        assert_eq!(
            netsh_add_rule_args(),
            "advfirewall firewall add rule name=\"LocalVoice\" dir=in action=allow \
             protocol=UDP localport=47820 profile=any"
        );
    }

    #[test]
    fn show_rule_args() {
        assert_eq!(
            netsh_show_rule_args().join(" "),
            "advfirewall firewall show rule name=LocalVoice"
        );
    }
}
