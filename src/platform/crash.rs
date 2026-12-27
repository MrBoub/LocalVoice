//! Making failures visible, and getting back on the air after a crash.
//!
//! The tray app has no console: without this, an error while starting or a
//! bug in one of the threads ends in silence, with nothing to look at. Worse,
//! a panic only ends *its own* thread, so the icon would stay green while
//! nobody hears anything.
//!
//! * [`show_error`]: a message box plus a line in the log.
//! * [`install`]: a panic in any thread is logged, and the app starts itself
//!   again. If it had only just started, a new start would probably fail the
//!   same way: then it shows the message instead.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::cli::RESTART_ARG;

/// Crashing sooner than this after the start: no new attempt.
const MIN_UPTIME: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reaction {
    Restart,
    ShowMessage,
}

fn reaction(uptime: Duration) -> Reaction {
    if uptime >= MIN_UPTIME {
        Reaction::Restart
    } else {
        Reaction::ShowMessage
    }
}

/// Message box (blocks until it is closed) plus a log line.
pub fn show_error(title: &str, text: &str) {
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND,
    };
    crate::logfile::try_line(&format!("{title}: {text}"));
    // SAFETY: both strings live until the call returns; no owner window.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(title),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// Starts this exe with [`RESTART_ARG`]. Not with `std::process::Command`:
/// that lets the new process inherit handles, and with the network socket
/// among them our port would stay taken.
fn start_again() -> Option<()> {
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW,
    };
    let exe = std::env::current_exe().ok()?;
    let command = format!("\"{}\" {RESTART_ARG}", exe.display());
    let mut command: Vec<u16> = command.encode_utf16().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: all pointers live until the call returns; the command line is
    // a writable, zero-terminated buffer as CreateProcessW requires.
    unsafe {
        CreateProcessW(
            &HSTRING::from(exe.as_path()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(0),
            None,
            None,
            &startup,
            &mut process,
        )
        .ok()?;
        let _ = CloseHandle(process.hThread);
        let _ = CloseHandle(process.hProcess);
    }
    Some(())
}

/// From now on a panic in any thread restarts the app (see module docs).
pub fn install() {
    static BUSY: AtomicBool = AtomicBool::new(false);
    let started = Instant::now();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        let thread = std::thread::current();
        let what = format!("{} (thread {})", info, thread.name().unwrap_or("?"));
        crate::logfile::try_line(&format!("CRASH: {what}"));
        if BUSY.swap(true, Ordering::SeqCst) {
            return; // another thread is already ending the process
        }
        let restarted = reaction(started.elapsed()) == Reaction::Restart && start_again().is_some();
        if !restarted {
            show_error(
                "LocalVoice is gestopt",
                &format!(
                    "Er ging iets mis in LocalVoice. Start het programma opnieuw. Gebeurt het \
                     weer, bewaar dan het logbestand (localvoice.log).\n\n{what}"
                ),
            );
        }
        std::process::exit(101);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_restart_loop() {
        assert_eq!(reaction(Duration::from_secs(5)), Reaction::ShowMessage);
        assert_eq!(reaction(Duration::from_secs(3600)), Reaction::Restart);
    }
}
