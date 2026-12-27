//! Opt out of Windows power throttling ("EcoQoS" / efficiency mode).
//!
//! Windows 10 1709+ and especially Windows 11 throttle processes they think
//! run "in the background": a tray app without a visible window fits that
//! picture. A throttled process gets a lower CPU clock and, on hybrid CPUs
//! (Intel 12th gen and later), is preferably scheduled on the efficiency
//! cores; Windows 11 also ignores its timer-resolution requests. For a voice
//! link that wakes every few milliseconds during a game, that means later
//! wake-ups and more jitter. MMCSS ("Pro Audio") raises thread priority but
//! does not switch this off, so we opt out explicitly for the whole process:
//! it costs nothing measurable (the threads sleep almost all the time).

/// Turns power throttling off for this process. Returns a Dutch log line.
/// Fails harmlessly on Windows versions without the API.
#[cfg(windows)]
pub fn disable_power_throttling() -> Result<&'static str, String> {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation,
        PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    };
    let control = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        // Bits in ControlMask are managed by us; StateMask 0 = "not throttled".
        ControlMask: control | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    let size = std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32;
    // SAFETY: the pseudo handle of the current process is always valid and
    // `state` is a properly initialised struct of the size we pass.
    let full = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const core::ffi::c_void,
            size,
        )
    };
    if full.is_ok() {
        return Ok("Energiebesparing (power throttling) uit voor LocalVoice");
    }
    // Windows 10 before 2004 does not know the timer-resolution bit: retry
    // with execution speed only.
    let speed_only = PROCESS_POWER_THROTTLING_STATE {
        ControlMask: control,
        ..state
    };
    // SAFETY: as above.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &speed_only as *const _ as *const core::ffi::c_void,
            size,
        )
    }
    .map(|()| "Energiebesparing (power throttling) uit voor LocalVoice (zonder timer-deel)")
    .map_err(|e| format!("power throttling uitzetten mislukt: {e}"))
}
