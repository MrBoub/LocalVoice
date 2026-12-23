//! Small append-only log file: `%APPDATA%\LocalVoice\localvoice.log`.
//!
//! * Rotates at 1 MB: the old file becomes `localvoice.log.1` (one backup).
//! * Never used from the realtime audio threads (it locks and does file I/O).
//!   Those threads only update counters; the control thread compares them
//!   and logs the changes.
//! * Before [`init`] (or if the file can't be opened) lines are dropped, or
//!   go to stderr when `LOCALVOICE_DEBUG` is set.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
#[cfg(not(windows))]
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 1024 * 1024;

struct Sink {
    path: PathBuf,
    file: File,
    written: u64,
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Opens (or creates) the log file. Safe to call more than once.
pub fn init(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let written = file.metadata().map(|m| m.len()).unwrap_or(0);
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Sink {
        path: path.to_path_buf(),
        file,
        written,
    });
    Ok(())
}

/// Path of the active log file, if [`init`] succeeded.
pub fn path() -> Option<PathBuf> {
    SINK.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.path.clone())
}

/// "2026-11-17 19:04:05", the clock on the wall.
#[cfg(windows)]
fn timestamp() -> String {
    // SAFETY: plain call without arguments.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// "2026-11-17 18:04:05 UTC" without pulling in a date crate.
#[cfg(not(windows))]
fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant), valid for the Unix era.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// Writes one line. Never panics; on errors the line is dropped.
pub fn line(msg: impl AsRef<str>) {
    write(
        &mut SINK.lock().unwrap_or_else(|e| e.into_inner()),
        msg.as_ref(),
    );
}

/// [`line`] for a crashing thread, which may itself hold the lock: gives up
/// after a moment instead of waiting for ever.
pub fn try_line(msg: &str) {
    for _ in 0..10 {
        match SINK.try_lock() {
            Ok(mut g) => return write(&mut g, msg),
            Err(std::sync::TryLockError::Poisoned(e)) => return write(&mut e.into_inner(), msg),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
}

fn write(sink: &mut Option<Sink>, msg: &str) {
    let text = format!("{} {msg}\n", timestamp());
    let Some(sink) = sink.as_mut() else {
        if std::env::var_os("LOCALVOICE_DEBUG").is_some() {
            eprint!("{text}");
        }
        return;
    };
    if sink.written + text.len() as u64 > MAX_BYTES {
        let backup = sink.path.with_extension("log.1");
        let _ = fs::remove_file(&backup);
        let _ = fs::rename(&sink.path, &backup);
        if let Ok(f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&sink.path)
        {
            sink.file = f;
            sink.written = 0;
        }
    }
    if sink.file.write_all(text.as_bytes()).is_ok() {
        sink.written += text.len() as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_format() {
        let t = timestamp();
        let example = if cfg!(windows) {
            "2026-11-17 19:04:05"
        } else {
            "2026-11-17 18:04:05 UTC"
        };
        assert_eq!(t.len(), example.len(), "{t}");
        assert!(t.starts_with("20"), "{t}");
    }

    #[test]
    fn writes_and_rotates() {
        let dir = std::env::temp_dir().join(format!("lv-log-test-{}", std::process::id()));
        let path = dir.join("localvoice.log");
        init(&path).unwrap();
        line("hallo");
        // Holding the lock ourselves: must not hang.
        let held = SINK.lock().unwrap();
        try_line("verloren");
        drop(held);
        try_line("gelukt");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("gelukt") && !text.contains("verloren"));
        assert!(fs::read_to_string(&path).unwrap().contains("hallo"));
        let big = "x".repeat(2000);
        for _ in 0..600 {
            line(&big);
        }
        assert!(path.with_extension("log.1").exists(), "rotated");
        assert!(fs::metadata(&path).unwrap().len() <= MAX_BYTES);
        *SINK.lock().unwrap() = None;
        let _ = fs::remove_dir_all(dir);
    }
}
