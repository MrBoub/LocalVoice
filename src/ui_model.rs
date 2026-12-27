//! The contract between the engine (audio/network) and the UI shell.
//!
//! Portable and free of GUI crates, so it is unit-tested everywhere and the
//! engine can depend on it without pulling in tray/egui code.
//!
//! Data flow (UI side only; the realtime capture/render threads never touch
//! any of this, they keep using atomics/SPSC rings toward the engine's
//! control thread):
//!
//! ```text
//!   UI (main thread)                         engine control thread
//!   ─────────────────                        ─────────────────────
//!   UiCommand ── std::sync::mpsc ─────────►  EngineSide::commands
//!   EngineHandle::snapshot() ◄── Arc<Mutex<UiSnapshot>> ── EngineSide::update()
//!   EngineHandle::poll_event() ◄── mpsc ──── EngineSide::emit()   (one-shot events)
//! ```
//!
//! The UI polls `snapshot()` a few times per second; the engine overwrites
//! it whenever something changes. One-shot facts that the UI must act on
//! exactly once (a pairing completed and must be persisted, a notice to
//! show) go through [`EngineEvent`].

use crate::config::PairedPeer;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Engine -> UI
// ---------------------------------------------------------------------------

/// Connection state; drives the tray colour.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineStatus {
    /// Looking for the paired PC (or not paired yet). Grey.
    Searching,
    /// Talking, mic open. Green.
    Connected { peer_name: String, latency_ms: f32 },
    /// Talking, our mic muted. Red. (Carries the peer so the status line can
    /// still say who we are connected to.)
    Muted { peer_name: String, latency_ms: f32 },
    /// Something needs attention (device lost, firewall...). Orange. The text
    /// is Dutch and shown verbatim in the tooltip and menu.
    Problem(String),
}

impl EngineStatus {
    /// `Connected` or `Muted` depending on `muted`.
    pub fn connected(peer_name: impl Into<String>, latency_ms: f32, muted: bool) -> Self {
        let peer_name = peer_name.into();
        if muted {
            EngineStatus::Muted {
                peer_name,
                latency_ms,
            }
        } else {
            EngineStatus::Connected {
                peer_name,
                latency_ms,
            }
        }
    }
}

/// Numbers for the "Statistieken" panel. Plain values; 0 = unknown/none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineStats {
    /// LocalVoice's own share of the delay, one direction: the other PC's
    /// capture period + jitter buffer + render queue. Excludes both
    /// headsets, wireless links and the Windows audio engine; the real
    /// figure comes from "Rondetijd meten".
    pub latency_ms: f32,
    /// Average jitter-buffer fill.
    pub buffer_ms: f32,
    /// Lowest fill in the last controller window (what the PI loop steers).
    pub trough_ms: f32,
    /// Current trough target.
    pub target_ms: f32,
    /// Adaptive headroom part of the target.
    pub headroom_ms: f32,
    /// Current resampler correction (+ = consuming faster).
    pub clock_ppm: f32,
    /// Total correction applied so far (resampling + skipped frames).
    pub effective_ppm: f32,
    pub capture_period_ms: f32,
    pub render_period_ms: f32,
    pub peer_capture_period_ms: f32,
    pub packets_received: u64,
    /// Frames concealed because the packet never arrived.
    pub packets_lost: u64,
    /// Packets that arrived too late (dropped).
    pub packets_late: u64,
    pub underruns: u64,
    pub skipped_frames: u64,
    /// Silent frames inserted to refill a nearly empty buffer.
    pub stalled_frames: u64,
    pub buffer_resets: u64,
    /// Noise gate currently passing audio.
    pub gate_open: bool,
    /// Tracked noise floor of the mic, dBFS.
    pub noise_floor_db: f32,
    /// Current mic level, dBFS (peak since the previous update).
    pub mic_level_db: f32,
    /// Gate open threshold, dBFS (level meter marker).
    pub gate_threshold_db: f32,
    /// Exclusive mode actually active (may differ from the setting after a
    /// fallback to shared mode).
    pub exclusive_mode: bool,
}

impl EngineStats {
    /// Packet loss in percent of expected packets.
    pub fn loss_percent(&self) -> f32 {
        let expected = self.packets_received + self.packets_lost;
        if expected == 0 {
            0.0
        } else {
            self.packets_lost as f32 * 100.0 / expected as f32
        }
    }

    /// Label/value rows for the statistics panel (Dutch).
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let yn = |b: bool| if b { "ja" } else { "nee" }.to_string();
        vec![
            (LATENCY_LABEL, format!("{:.1} ms", self.latency_ms)),
            ("Buffervulling", format!("{:.1} ms", self.buffer_ms)),
            (
                "Dal / doel",
                format!("{:.1} / {:.1} ms", self.trough_ms, self.target_ms),
            ),
            ("Headroom", format!("{:.1} ms", self.headroom_ms)),
            (
                "Resample-ratio",
                format!(
                    "{:+.1} ppm (totaal {:+.1})",
                    self.clock_ppm, self.effective_ppm
                ),
            ),
            (
                "Periodes (mic / headset / ander)",
                format!(
                    "{:.2} / {:.2} / {:.2} ms",
                    self.capture_period_ms, self.render_period_ms, self.peer_capture_period_ms
                ),
            ),
            (
                "Pakketverlies",
                format!(
                    "{} ({:.2} %), te laat {}",
                    self.packets_lost,
                    self.loss_percent(),
                    self.packets_late
                ),
            ),
            ("Underruns", self.underruns.to_string()),
            (
                "Frames weggegooid / ingevoegd",
                format!("{} / {}", self.skipped_frames, self.stalled_frames),
            ),
            (
                "Gate",
                format!(
                    "{}, mic {:.0} dB, ruisvloer {:.0} dB",
                    if self.gate_open { "open" } else { "dicht" },
                    self.mic_level_db,
                    self.noise_floor_db
                ),
            ),
            ("Exclusive mode actief", yn(self.exclusive_mode)),
        ]
    }
}

/// An audio endpoint the user can pick. `id` is the WASAPI endpoint id
/// stored in the config; `name` is the friendly name shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

impl AudioDevice {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
        }
    }
}

/// Both PCs show this; the user compares the code and confirms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingPrompt {
    /// Short authentication string, 0..=9999, always shown with 4 digits.
    pub code: u16,
    pub peer_name: String,
}

impl PairingPrompt {
    /// "0427"
    pub fn code_text(&self) -> String {
        format!("{:04}", self.code % 10_000)
    }
}

/// Progress of a "Koppelen…" session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PairingState {
    #[default]
    Idle,
    /// Pairing window open, waiting for the other PC.
    Waiting { seconds_left: u32 },
    /// Handshake done, waiting for the user to compare codes.
    Confirm(PairingPrompt),
    /// Pairing ended without result; Dutch reason.
    Failed(String),
}

/// Everything the UI shows. Cheap to clone (polled a few times per second).
#[derive(Debug, Clone, PartialEq)]
pub struct UiSnapshot {
    pub status: EngineStatus,
    /// The mute switch itself (also meaningful while searching).
    pub muted: bool,
    pub stats: EngineStats,
    pub capture_devices: Vec<AudioDevice>,
    pub render_devices: Vec<AudioDevice>,
    /// Names of the devices in use now (empty: none).
    pub mic_name: String,
    pub out_name: String,
    pub pairing: PairingState,
    /// No discovery packets for 10 s: offer "Firewall-regel toevoegen".
    pub firewall_suspected: bool,
    /// Windows' privacy settings keep the microphone closed.
    pub mic_blocked: bool,
    /// Settings, devices and live numbers of the other PC (while connected).
    pub remote: Option<RemoteView>,
    /// "Rondetijd meten" started on this PC.
    pub round_trip: RoundTripView,
    /// The other PC is measuring and our mic is ungated: "Meting bezig".
    pub measuring_here: bool,
    /// Summary of this conversation ([`crate::tally`]), after half a minute.
    pub conversation: Option<String>,
    /// Experiment that would make this conversation faster (key, ms); see
    /// [`crate::tally::Tally::advice`].
    pub advice: Option<(&'static str, f64)>,
    /// "Hoor jezelf" is on.
    pub hearing_self: bool,
    /// Measuring for the other PC's comparison: chirps instead of our voice.
    pub helping: bool,
    /// "Automatisch vergelijken" on this PC.
    pub compare: CompareView,
}

/// State of "Automatisch vergelijken" ([`crate::compare`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum CompareView {
    #[default]
    Idle,
    Running(crate::compare::Status),
    Done(crate::compare::Outcome),
    /// Dutch reason.
    Failed(String),
}

/// Dutch text shown on the measured PC while its gate is open.
pub const MEASURING_HERE: &str =
    "Meting bezig: de andere pc meet de rondetijd (microfoon max. 10 s open)";

/// How long "Hoor jezelf" lasts, seconds.
pub const HEAR_SELF_S: u64 = 20;

/// Dutch text on the PC that sends the chirps for the other's comparison.
pub const HELPING: &str =
    "De andere pc vergelijkt instellingen: in plaats van jouw stem hoort de ander even piepjes.";

/// State of a round-trip measurement started on this PC.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum RoundTripView {
    #[default]
    Idle,
    /// Waiting for the other PC to agree.
    Waiting,
    /// Chirps playing, 0..1 done.
    Running(f32),
    Done {
        /// "Rondetijd 87.3 ms (spreiding 0.4 ms, 5/5 chirps, ...)"
        line: String,
        /// Advice when unreliable.
        tip: Option<String>,
        /// Full text for "Statistieken kopiëren" (result, per chirp,
        /// experiments of both PCs).
        report: String,
    },
    /// Dutch reason, e.g. "Andere pc staat dit niet toe".
    Failed(String),
}

impl RoundTripView {
    pub fn busy(&self) -> bool {
        matches!(self, RoundTripView::Waiting | RoundTripView::Running(_))
    }

    /// One line for the window.
    pub fn status_text(&self) -> Option<String> {
        match self {
            RoundTripView::Idle => None,
            RoundTripView::Waiting => Some("Wachten op de andere pc...".into()),
            RoundTripView::Running(f) => Some(format!(
                "Meten... {:.0} % (5 piepjes in de headset van de ander)",
                f * 100.0
            )),
            RoundTripView::Done { line, .. } => Some(line.clone()),
            RoundTripView::Failed(why) => Some(format!("Meting mislukt: {why}")),
        }
    }
}

/// Label of [`EngineStats::latency_ms`] (also used for the other PC).
pub const LATENCY_LABEL: &str = "Vertraging netwerk + buffer";
/// What that number leaves out (hover text / note under the statistics).
pub const LATENCY_NOTE: &str = "Alleen het deel van LocalVoice zelf: netwerk en buffer. \
     Headsets, draadloze verbinding en de Windows-geluidsengine komen er nog bij. \
     De echte vertraging meet je met Rondetijd meten (bij Andere pc).";

/// What we know about the other PC (M9).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RemoteView {
    pub state: crate::remote::RemoteState,
    pub devices: crate::remote::RemoteDevices,
    /// Fast level meter of that PC (less than a second old), while this PC
    /// asks for it (`UiCommand::WatchRemoteLevels`).
    pub levels: Option<crate::remote::RemoteLevels>,
}

impl RemoteView {
    /// That PC runs another LocalVoice build ("" = too old to say).
    pub fn version_differs(&self) -> bool {
        self.state.version != crate::VERSION
    }

    /// Why you do not hear the other person, if that is on their side.
    pub fn silence_reason(&self) -> Option<&'static str> {
        if self.state.no_sound {
            Some("De andere pc heeft geen geluid: microfoon of koptelefoon werkt daar niet.")
        } else if self.state.muted {
            Some("De ander heeft de microfoon gedempt.")
        } else {
            None
        }
    }
}

impl Default for UiSnapshot {
    fn default() -> Self {
        Self {
            status: EngineStatus::Searching,
            muted: false,
            stats: EngineStats::default(),
            capture_devices: Vec::new(),
            render_devices: Vec::new(),
            mic_name: String::new(),
            out_name: String::new(),
            pairing: PairingState::Idle,
            firewall_suspected: false,
            mic_blocked: false,
            remote: None,
            round_trip: RoundTripView::Idle,
            measuring_here: false,
            conversation: None,
            advice: None,
            hearing_self: false,
            helping: false,
            compare: CompareView::Idle,
        }
    }
}

impl UiSnapshot {
    /// The pairing code prompt, if one is waiting for confirmation.
    pub fn pairing_prompt(&self) -> Option<&PairingPrompt> {
        match &self.pairing {
            PairingState::Confirm(p) => Some(p),
            _ => None,
        }
    }
}

/// One-shot notifications from the engine.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// The other PC changed one of our settings (allowed by the user): the UI
    /// applies it exactly like a local change, so it is saved and shown.
    RemoteSet(crate::remote::RemoteSet),
    /// The Windows name of the paired PC became known or changed: replaces
    /// the placeholder name in `config.toml`.
    PeerName(String),
    /// Pairing confirmed on both sides: the UI stores this in `config.toml`.
    Paired(PairedPeer),
    /// LocalVoice was started a second time: show the settings window.
    ShowWindow,
    /// Something the user should know once (e.g. "Microfoon bezet:
    /// terugval naar gedeelde modus"). Dutch.
    Notice(String),
}

// ---------------------------------------------------------------------------
// UI -> Engine
// ---------------------------------------------------------------------------

/// Commands from the UI. Settings commands carry the new value; the UI has
/// already persisted it to `config.toml`.
#[derive(Debug, Clone, PartialEq)]
pub enum UiCommand {
    /// Hotkey or menu "Dempen". The engine plays the local beep.
    ToggleMute,
    /// 0.0..=2.0
    SetVolume(f32),
    /// -1.0..=1.0 (see `Config::sensitivity`)
    SetSensitivity(f32),
    /// Endpoint ids; `None` = follow the Windows default.
    SetDevices {
        capture: Option<String>,
        render: Option<String>,
    },
    SetLowLatency(bool),
    /// Open a 60 s pairing window ("Koppelen…").
    StartPairing,
    /// `true` = codes match. `false` = cancel the pairing session in
    /// whatever state it is.
    ConfirmPairing(bool),
    /// Delete the stored partner key ("Koppeling vergeten").
    ForgetPairing,
    /// Write/remove the `HKCU\...\Run` entry.
    SetAutostart(bool),
    /// Run the elevated `netsh` firewall rule (UAC prompt).
    AddFirewallRule,
    /// The UI is exiting; stop everything.
    Quit,
    /// "Andere pc mag mijn instellingen wijzigen".
    SetAllowRemote(bool),
    /// Change a setting on the other PC.
    Remote(crate::remote::RemoteSet),
    /// Experiment toggles changed (local only; reopens audio).
    SetExperiments(crate::experiments::Experiments),
    /// "Rondetijd meten": measure the round trip via the other PC.
    MeasureRoundTrip,
    /// Start / stop "Automatisch vergelijken".
    StartCompare,
    StopCompare,
    /// "Bromfilter" (mic high-pass) on/off.
    SetHighPass(bool),
    /// "Hoor jezelf" on or off (switches itself off after [`HEAR_SELF_S`]).
    HearSelf(bool),
    /// The "Andere pc" section is visible: keep its level meter coming.
    /// Sent about once a second while shown.
    WatchRemoteLevels,
}

/// What the UI needs from the engine. Implemented by [`EngineLink`] (the
/// real engine uses that) and [`MockEngine`].
pub trait EngineHandle {
    /// A sender for commands. Cloned by the UI, so commands can be sent from
    /// the tray/hotkey callbacks too.
    fn command_sender(&self) -> Sender<UiCommand>;

    /// Latest state. Called on the UI thread a few times per second.
    fn snapshot(&self) -> UiSnapshot;

    /// Next pending one-shot event, if any.
    fn poll_event(&self) -> Option<EngineEvent> {
        None
    }

    /// Send one command (ignores a disconnected engine).
    fn send(&self, cmd: UiCommand) {
        let _ = self.command_sender().send(cmd);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// UI end of the engine connection. Create with [`engine_link`].
pub struct EngineLink {
    commands: Sender<UiCommand>,
    state: Arc<Mutex<UiSnapshot>>,
    events: Receiver<EngineEvent>,
}

/// Engine end of the connection (lives on the engine's control thread).
pub struct EngineSide {
    /// Commands from the UI. Use `try_recv` in the control loop.
    pub commands: Receiver<UiCommand>,
    state: Arc<Mutex<UiSnapshot>>,
    events: Sender<EngineEvent>,
}

/// Create a connected UI/engine pair, starting from `initial`.
pub fn engine_link(initial: UiSnapshot) -> (EngineLink, EngineSide) {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let state = Arc::new(Mutex::new(initial));
    (
        EngineLink {
            commands: cmd_tx,
            state: state.clone(),
            events: ev_rx,
        },
        EngineSide {
            commands: cmd_rx,
            state,
            events: ev_tx,
        },
    )
}

impl EngineHandle for EngineLink {
    fn command_sender(&self) -> Sender<UiCommand> {
        self.commands.clone()
    }
    fn snapshot(&self) -> UiSnapshot {
        lock(&self.state).clone()
    }
    fn poll_event(&self) -> Option<EngineEvent> {
        self.events.try_recv().ok()
    }
}

impl EngineSide {
    /// Modify the shared snapshot. Keep the closure short (it holds a lock
    /// the UI thread also takes). Never call from a realtime audio thread.
    pub fn update(&self, f: impl FnOnce(&mut UiSnapshot)) {
        f(&mut lock(&self.state));
    }

    /// Current snapshot (copy).
    pub fn snapshot(&self) -> UiSnapshot {
        lock(&self.state).clone()
    }

    /// A sender for events, for worker threads (e.g. the firewall prompt).
    pub fn event_sender(&self) -> Sender<EngineEvent> {
        self.events.clone()
    }

    /// Queue a one-shot event for the UI.
    pub fn emit(&self, event: EngineEvent) {
        let _ = self.events.send(event);
    }
}

// ---------------------------------------------------------------------------
// Presentation helpers (pure, tested)
// ---------------------------------------------------------------------------

/// What the user should see for the engine's state, most urgent first: no
/// sound at all, then a live connection, then why it cannot connect.
pub fn engine_status(
    link: crate::link::LinkStatus,
    peer_name: &str,
    latency_ms: f32,
    muted: bool,
    audio_error: Option<&str>,
    version_mismatch: Option<String>,
    notice: Option<&str>,
) -> EngineStatus {
    if let Some(e) = audio_error {
        // Also while connected: a green icon without sound would be a lie.
        return EngineStatus::Problem(audio_error_text(e));
    }
    if link == crate::link::LinkStatus::Connected {
        return EngineStatus::connected(peer_name, latency_ms, muted);
    }
    match (version_mismatch, notice) {
        // Can never connect: say so instead of "searching" forever.
        (Some(v), _) => EngineStatus::Problem(v),
        (None, Some(n)) => EngineStatus::Problem(n.into()),
        (None, None) => EngineStatus::Searching,
    }
}

/// Text of a device drop-down. `open` = name of the device in use, shown
/// behind "Windows-standaard" so you can see what that is.
pub fn device_text(chosen: &Option<String>, devices: &[AudioDevice], open: &str) -> String {
    match chosen {
        None if open.is_empty() => DEFAULT_DEVICE.into(),
        None => format!("{DEFAULT_DEVICE} ({open})"),
        Some(id) => devices
            .iter()
            .find(|d| &d.id == id)
            .map_or_else(|| "Niet aangesloten apparaat".into(), |d| d.name.clone()),
    }
}

/// The "follow Windows" choice in the device drop-downs.
pub const DEFAULT_DEVICE: &str = "Windows-standaard";

/// Seconds left in the 60 s pairing window (at least 1 while it is open).
pub fn pairing_seconds_left(elapsed: std::time::Duration) -> u32 {
    let window = crate::link::LinkConfig::default().pairing_window;
    (window.saturating_sub(elapsed).as_secs_f32().ceil() as u32).max(1)
}

/// The error of a microphone that Windows' privacy settings keep closed
/// (E_ACCESSDENIED): plugging in the headset again does not help then.
pub fn mic_blocked(e: &str) -> bool {
    e.starts_with("Capture") && e.to_ascii_lowercase().contains("0x80070005")
}

/// Dutch text for a sound device that does not open ("Capture: ..." /
/// "Render: ..." from the audio backend).
pub fn audio_error_text(e: &str) -> String {
    if mic_blocked(e) {
        return "Geen geluid: Windows geeft apps geen toegang tot de microfoon. Zet in de \
                privacy-instellingen van Windows \"Bureaublad-apps toegang geven tot je \
                microfoon\" aan."
            .into();
    }
    let what = if e.starts_with("Capture") {
        "de microfoon kan niet worden geopend"
    } else if e.starts_with("Render") {
        "de koptelefoon kan niet worden geopend"
    } else {
        "een geluidsapparaat kan niet worden geopend"
    };
    format!("Geen geluid: {what}. Is de headset aangesloten? LocalVoice blijft het proberen. ({e})")
}

/// Tray icon colour (spec "Tray-icoon").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrayColour {
    Grey,
    Green,
    Red,
    Orange,
}

impl TrayColour {
    pub const ALL: [TrayColour; 4] = [
        TrayColour::Grey,
        TrayColour::Green,
        TrayColour::Red,
        TrayColour::Orange,
    ];

    pub fn rgb(self) -> [u8; 3] {
        match self {
            TrayColour::Grey => [0x8c, 0x8c, 0x8c],
            TrayColour::Green => [0x2e, 0xb8, 0x4b],
            TrayColour::Red => [0xe0, 0x3c, 0x31],
            TrayColour::Orange => [0xf2, 0x91, 0x11],
        }
    }
}

/// Green = connected, red = connected + muted, grey = searching,
/// orange = problem.
pub fn tray_colour(status: &EngineStatus) -> TrayColour {
    match status {
        EngineStatus::Searching => TrayColour::Grey,
        EngineStatus::Connected { .. } => TrayColour::Green,
        EngineStatus::Muted { .. } => TrayColour::Red,
        EngineStatus::Problem(_) => TrayColour::Orange,
    }
}

/// First line of the tray menu, e.g. "● Verbonden met PC-NAAM (24 ms +
/// headsets)": the number is only LocalVoice's own share (see
/// [`LATENCY_NOTE`]).
pub fn status_line(status: &EngineStatus, paired: bool) -> String {
    match status {
        EngineStatus::Searching if paired => "○ Zoekt naar de andere pc…".into(),
        EngineStatus::Searching => "○ Niet gekoppeld — kies Koppelen…".into(),
        EngineStatus::Connected {
            peer_name,
            latency_ms,
        } => format!("● Verbonden met {peer_name} ({latency_ms:.0} ms + headsets)"),
        EngineStatus::Muted {
            peer_name,
            latency_ms,
        } => format!("● Gedempt — verbonden met {peer_name} ({latency_ms:.0} ms + headsets)"),
        EngineStatus::Problem(msg) => format!("⚠ {msg}"),
    }
}

/// Max tooltip length in UTF-16 units (`NOTIFYICONDATAW::szTip` is 128
/// including the terminator).
pub const TOOLTIP_MAX: usize = 127;

/// Tray tooltip: "LocalVoice — <status>", truncated to fit Windows.
pub fn tooltip(status: &EngineStatus, paired: bool) -> String {
    let line = status_line(status, paired);
    let line = line.trim_start_matches(['●', '○', '⚠', ' ']);
    truncate_utf16(&format!("LocalVoice — {line}"), TOOLTIP_MAX)
}

/// Truncate to at most `max` UTF-16 code units, ending in "…" if cut.
pub fn truncate_utf16(s: &str, max: usize) -> String {
    if s.encode_utf16().count() <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        if used + c.len_utf16() > max.saturating_sub(1) {
            break;
        }
        used += c.len_utf16();
        out.push(c);
    }
    out.push('…');
    out
}

/// "Dempen" menu text with the hotkey in the right-aligned accelerator
/// column (a tab in a Win32 menu item text right-aligns what follows).
pub fn mute_menu_text(hotkey: &str) -> String {
    format!("Dempen\t{hotkey}")
}

/// An anti-aliased filled circle with a slightly darker 1 px rim, as
/// straight (non-premultiplied) RGBA, `size * size * 4` bytes. Used for the
/// tray icon so no image files are needed.
pub fn circle_rgba(size: u32, rgb: [u8; 3]) -> Vec<u8> {
    let n = size as usize;
    let mut out = vec![0u8; n * n * 4];
    if n == 0 {
        return out;
    }
    let c = size as f32 / 2.0;
    let radius = c - 0.5; // keep a half-pixel margin
    let rim = (size as f32 / 16.0).max(1.0);
    let dark = rgb.map(|v| (v as f32 * 0.6) as u8);
    for y in 0..n {
        for x in 0..n {
            let dx = x as f32 + 0.5 - c;
            let dy = y as f32 + 0.5 - c;
            let d = (dx * dx + dy * dy).sqrt();
            // Coverage: 1 inside, 0 outside, linear across the 1 px edge.
            let alpha = (radius - d + 0.5).clamp(0.0, 1.0);
            if alpha == 0.0 {
                continue;
            }
            // Blend from fill to rim colour across the rim band.
            let t = (d - (radius - rim)).clamp(0.0, 1.0);
            let i = (y * n + x) * 4;
            for k in 0..3 {
                out[i + k] = (rgb[k] as f32 * (1.0 - t) + dark[k] as f32 * t).round() as u8;
            }
            out[i + 3] = (alpha * 255.0).round() as u8;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Mock engine (for demos and UI tests)
// ---------------------------------------------------------------------------

/// Name the mock uses for the other PC.
pub const MOCK_PEER: &str = "SPEL-PC";
/// Pairing code the mock shows.
pub const MOCK_CODE: u16 = 4821;

/// Deterministic state machine behind [`MockEngine`]; drive it with
/// [`MockSim::apply`] and [`MockSim::tick`].
///
/// Script while paired: searching 2 s → connected (latency wobbles
/// 18–26 ms) → every 40 s of connection a 4 s "headset losgekoppeld"
/// problem → connected again. While unpaired it keeps searching and after
/// 10 s suspects the firewall. "Koppelen…" finds the peer after 2 s and
/// shows code 4821.
#[derive(Debug, Clone)]
pub struct MockSim {
    pub snapshot: UiSnapshot,
    pub paired: bool,
    /// Every command received, in order (for tests).
    pub log: Vec<UiCommand>,
    pub quit: bool,
    pub volume: f32,
    pub sensitivity: f32,
    pub low_latency: bool,
    pub autostart: bool,
    events: Vec<EngineEvent>,
    /// Seconds in the current connection phase.
    phase_t: f32,
    pairing_t: f32,
    total_t: f32,
}

impl MockSim {
    pub fn new(paired: bool) -> Self {
        let snapshot = UiSnapshot {
            capture_devices: vec![
                AudioDevice::new("{mock-mic-1}", "Microfoon (USB-headset)"),
                AudioDevice::new("{mock-mic-2}", "Microfoon (Realtek Audio)"),
            ],
            render_devices: vec![
                AudioDevice::new("{mock-out-1}", "Hoofdtelefoon (USB-headset)"),
                AudioDevice::new("{mock-out-2}", "Luidsprekers (Realtek Audio)"),
            ],
            conversation: Some("1 u 12 min, vertraging gem. 21 ms (19-34), geen haperingen".into()),
            compare: CompareView::Done(crate::compare::Outcome::demo()),
            ..UiSnapshot::default()
        };
        MockSim {
            snapshot,
            paired,
            log: Vec::new(),
            quit: false,
            volume: 1.0,
            sensitivity: 0.0,
            low_latency: false,
            autostart: false,
            events: Vec::new(),
            phase_t: 0.0,
            pairing_t: 0.0,
            total_t: 0.0,
        }
    }

    /// Take queued one-shot events.
    pub fn drain_events(&mut self) -> Vec<EngineEvent> {
        std::mem::take(&mut self.events)
    }

    fn connected_peer(&self) -> Option<(String, f32)> {
        match &self.snapshot.status {
            EngineStatus::Connected {
                peer_name,
                latency_ms,
            }
            | EngineStatus::Muted {
                peer_name,
                latency_ms,
            } => Some((peer_name.clone(), *latency_ms)),
            _ => None,
        }
    }

    pub fn apply(&mut self, cmd: UiCommand) {
        self.log.push(cmd.clone());
        match cmd {
            UiCommand::ToggleMute => {
                self.snapshot.muted = !self.snapshot.muted;
                if let Some((peer, lat)) = self.connected_peer() {
                    self.snapshot.status = EngineStatus::connected(peer, lat, self.snapshot.muted);
                }
            }
            UiCommand::SetVolume(v) => self.volume = v,
            UiCommand::SetSensitivity(s) => self.sensitivity = s,
            UiCommand::SetDevices { .. } => {}
            UiCommand::SetLowLatency(on) => {
                self.low_latency = on;
                self.snapshot.stats.exclusive_mode = on;
                if on {
                    self.events.push(EngineEvent::Notice(
                        "Lage-latency modus aan (demo): exclusive mode actief.".into(),
                    ));
                }
            }
            UiCommand::StartPairing => {
                self.pairing_t = 0.0;
                self.snapshot.pairing = PairingState::Waiting { seconds_left: 60 };
            }
            UiCommand::ConfirmPairing(ok) => {
                let was_prompt = self.snapshot.pairing_prompt().is_some();
                self.snapshot.pairing = PairingState::Idle;
                if ok && was_prompt {
                    self.paired = true;
                    self.snapshot.firewall_suspected = false;
                    self.events.push(EngineEvent::Paired(PairedPeer {
                        public_key_hex: "ab".repeat(32),
                        display_name: MOCK_PEER.into(),
                    }));
                    self.phase_t = 0.0;
                }
            }
            UiCommand::ForgetPairing => {
                self.paired = false;
                self.phase_t = 0.0;
                self.total_t = 0.0;
                self.snapshot.status = EngineStatus::Searching;
            }
            UiCommand::SetAutostart(on) => self.autostart = on,
            UiCommand::AddFirewallRule => {
                self.snapshot.firewall_suspected = false;
                self.total_t = 0.0;
            }
            UiCommand::Quit => self.quit = true,
            UiCommand::SetAllowRemote(_)
            | UiCommand::Remote(_)
            | UiCommand::SetExperiments(_)
            | UiCommand::MeasureRoundTrip
            | UiCommand::StartCompare
            | UiCommand::StopCompare
            | UiCommand::SetHighPass(_)
            | UiCommand::HearSelf(_)
            | UiCommand::WatchRemoteLevels => {}
        }
    }

    /// Advance simulated time by `dt` seconds.
    pub fn tick(&mut self, dt: f32) {
        self.total_t += dt;
        self.phase_t += dt;

        // Pairing session.
        match self.snapshot.pairing.clone() {
            PairingState::Waiting { .. } => {
                self.pairing_t += dt;
                if self.pairing_t >= 2.0 {
                    self.snapshot.pairing = PairingState::Confirm(PairingPrompt {
                        code: MOCK_CODE,
                        peer_name: MOCK_PEER.into(),
                    });
                } else {
                    self.snapshot.pairing = PairingState::Waiting {
                        seconds_left: (60.0 - self.pairing_t).ceil() as u32,
                    };
                }
            }
            PairingState::Confirm(_) => {
                self.pairing_t += dt;
                if self.pairing_t >= 60.0 {
                    self.snapshot.pairing =
                        PairingState::Failed("Tijd verstreken. Probeer opnieuw.".into());
                }
            }
            PairingState::Idle | PairingState::Failed(_) => {}
        }

        if !self.paired {
            self.snapshot.status = EngineStatus::Searching;
            self.snapshot.firewall_suspected = self.total_t >= 10.0;
            self.snapshot.stats = EngineStats {
                exclusive_mode: self.low_latency,
                ..EngineStats::default()
            };
            return;
        }

        // Paired: searching 2 s, then a 44 s cycle: 40 s connected, 4 s problem.
        let muted = self.snapshot.muted;
        if self.phase_t < 2.0 {
            self.snapshot.status = EngineStatus::Searching;
            return;
        }
        let cycle = (self.phase_t - 2.0) % 44.0;
        let wobble = (self.total_t * 0.7).sin() * 4.0;
        let latency = 22.0 + wobble;
        self.snapshot.status = if cycle < 40.0 {
            EngineStatus::connected(MOCK_PEER, latency, muted)
        } else {
            EngineStatus::Problem(
                "Headset losgekoppeld — overschakelen naar standaardapparaat".into(),
            )
        };
        let s = &mut self.snapshot.stats;
        s.latency_ms = latency;
        s.buffer_ms = 9.0 + wobble * 0.5;
        s.trough_ms = 6.5 + wobble * 0.25;
        s.target_ms = 7.0;
        s.headroom_ms = 0.0;
        s.clock_ppm = 42.0 + (self.total_t * 0.1).sin() * 3.0;
        s.effective_ppm = 41.8;
        s.capture_period_ms = 10.0;
        s.render_period_ms = 10.0;
        s.peer_capture_period_ms = 2.67;
        s.packets_received = (self.total_t * 200.0) as u64;
        s.packets_lost = (self.total_t / 30.0) as u64;
        s.gate_open = !muted && (self.total_t * 1.3).sin() > 0.2;
        s.noise_floor_db = -62.0;
        s.mic_level_db = if s.gate_open { -24.0 } else { -60.0 };
        s.exclusive_mode = self.low_latency;
    }
}

/// A fake engine on a background thread, cycling through the states of
/// [`MockSim`] in real time. For `examples/ui_demo.rs` and UI tests.
pub struct MockEngine {
    link: EngineLink,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<MockSim>>,
}

impl MockEngine {
    /// Start the mock. `paired = false` starts unpaired (grey, firewall hint
    /// after 10 s; use "Koppelen…").
    pub fn start(paired: bool) -> Self {
        let mut sim = MockSim::new(paired);
        sim.tick(0.0);
        let (link, side) = engine_link(sim.snapshot.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = std::thread::Builder::new()
            .name("mock-engine".into())
            .spawn(move || {
                let mut last = Instant::now();
                while !stop2.load(Ordering::Relaxed) && !sim.quit {
                    while let Ok(cmd) = side.commands.try_recv() {
                        sim.apply(cmd);
                    }
                    let now = Instant::now();
                    sim.tick((now - last).as_secs_f32());
                    last = now;
                    let snap = sim.snapshot.clone();
                    side.update(|s| *s = snap);
                    for ev in sim.drain_events() {
                        side.emit(ev);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                // Commands sent just before stopping still count.
                while let Ok(cmd) = side.commands.try_recv() {
                    sim.apply(cmd);
                }
                sim
            })
            .expect("spawn mock engine thread");
        MockEngine {
            link,
            stop,
            thread: Some(thread),
        }
    }

    /// Stop the thread and return the final simulator state.
    pub fn finish(mut self) -> MockSim {
        self.stop.store(true, Ordering::Relaxed);
        self.thread
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_else(|| MockSim::new(false))
    }
}

impl Drop for MockEngine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl EngineHandle for MockEngine {
    fn command_sender(&self) -> Sender<UiCommand> {
        self.link.command_sender()
    }
    fn snapshot(&self) -> UiSnapshot {
        self.link.snapshot()
    }
    fn poll_event(&self) -> Option<EngineEvent> {
        self.link.poll_event()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_mapping() {
        assert_eq!(tray_colour(&EngineStatus::Searching), TrayColour::Grey);
        assert_eq!(
            tray_colour(&EngineStatus::connected("A", 20.0, false)),
            TrayColour::Green
        );
        assert_eq!(
            tray_colour(&EngineStatus::connected("A", 20.0, true)),
            TrayColour::Red
        );
        assert_eq!(
            tray_colour(&EngineStatus::Problem("x".into())),
            TrayColour::Orange
        );
        // All four colours are distinct.
        let mut rgbs: Vec<_> = TrayColour::ALL.iter().map(|c| c.rgb()).collect();
        rgbs.sort();
        rgbs.dedup();
        assert_eq!(rgbs.len(), 4);
    }

    #[test]
    fn status_lines() {
        assert_eq!(
            status_line(&EngineStatus::connected("PC-NAAM", 24.4, false), true),
            "● Verbonden met PC-NAAM (24 ms + headsets)"
        );
        assert_eq!(
            status_line(&EngineStatus::connected("PC-NAAM", 24.6, true), true),
            "● Gedempt — verbonden met PC-NAAM (25 ms + headsets)"
        );
        assert!(status_line(&EngineStatus::Searching, true).contains("Zoekt"));
        assert!(status_line(&EngineStatus::Searching, false).contains("Niet gekoppeld"));
        assert_eq!(
            status_line(&EngineStatus::Problem("Firewall".into()), true),
            "⚠ Firewall"
        );
        assert_eq!(mute_menu_text("Ctrl+Alt+M"), "Dempen\tCtrl+Alt+M");
    }

    #[test]
    fn tooltip_fits_windows_limit() {
        let t = tooltip(&EngineStatus::connected("PC", 3.0, false), true);
        assert_eq!(t, "LocalVoice — Verbonden met PC (3 ms + headsets)");
        let long = EngineStatus::Problem("é😀".repeat(100));
        let t = tooltip(&long, true);
        assert!(t.encode_utf16().count() <= TOOLTIP_MAX);
        assert!(t.ends_with('…'));
        assert_eq!(truncate_utf16("abc", 3), "abc");
        assert_eq!(truncate_utf16("abcd", 3), "ab…");
        // Never splits a surrogate pair.
        assert_eq!(truncate_utf16("a😀b", 3), "a…");
    }

    #[test]
    fn circle_icon_pixels() {
        for size in [16u32, 20, 24, 32, 48] {
            let px = circle_rgba(size, [10, 200, 30]);
            assert_eq!(px.len(), (size * size * 4) as usize);
            let at = |x: u32, y: u32| {
                let i = ((y * size + x) * 4) as usize;
                [px[i], px[i + 1], px[i + 2], px[i + 3]]
            };
            assert_eq!(at(size / 2, size / 2), [10, 200, 30, 255], "size {size}");
            assert_eq!(at(0, 0)[3], 0, "corner transparent");
            assert_eq!(at(size - 1, size - 1)[3], 0);
            // Edge pixel on the horizontal axis is (partly) covered and darker.
            let edge = at(0, size / 2);
            assert!(edge[3] > 0 && edge[1] < 200, "{edge:?}");
            // Symmetric.
            assert_eq!(at(1, size / 2), at(size - 2, size / 2));
        }
        assert!(circle_rgba(0, [0, 0, 0]).is_empty());
    }

    #[test]
    fn stats_rows_and_loss() {
        let s = EngineStats {
            packets_received: 990,
            packets_lost: 10,
            gate_open: true,
            ..EngineStats::default()
        };
        assert!((s.loss_percent() - 1.0).abs() < 1e-6);
        assert_eq!(EngineStats::default().loss_percent(), 0.0);
        let rows = s.rows();
        assert!(rows
            .iter()
            .any(|(k, v)| *k == "Gate" && v.starts_with("open")));
        assert!(rows.iter().any(|(_, v)| v.contains("1.00 %")));
    }

    #[test]
    fn pairing_code_text() {
        let p = |code| PairingPrompt {
            code,
            peer_name: "X".into(),
        };
        assert_eq!(p(7).code_text(), "0007");
        assert_eq!(p(4821).code_text(), "4821");
        assert_eq!(p(65535).code_text(), "5535");
    }

    #[test]
    fn engine_link_round_trip() {
        let (ui, engine) = engine_link(UiSnapshot::default());
        ui.send(UiCommand::ToggleMute);
        ui.command_sender().send(UiCommand::SetVolume(0.5)).unwrap();
        assert_eq!(engine.commands.try_recv(), Ok(UiCommand::ToggleMute));
        assert_eq!(engine.commands.try_recv(), Ok(UiCommand::SetVolume(0.5)));
        engine.update(|s| {
            s.muted = true;
            s.status = EngineStatus::connected("B", 10.0, true);
        });
        assert!(ui.snapshot().muted);
        assert_eq!(engine.snapshot(), ui.snapshot());
        assert_eq!(ui.poll_event(), None);
        engine.emit(EngineEvent::Notice("hoi".into()));
        assert_eq!(ui.poll_event(), Some(EngineEvent::Notice("hoi".into())));
        // Dropping the engine side must not make the UI side panic.
        drop(engine);
        ui.send(UiCommand::Quit);
        let _ = ui.snapshot();
        assert_eq!(ui.poll_event(), None);
    }

    fn run(sim: &mut MockSim, seconds: f32) {
        let steps = (seconds / 0.1).round() as usize;
        for _ in 0..steps {
            sim.tick(0.1);
        }
    }

    #[test]
    fn mock_paired_script() {
        let mut sim = MockSim::new(true);
        run(&mut sim, 1.0);
        assert_eq!(sim.snapshot.status, EngineStatus::Searching);
        run(&mut sim, 2.0);
        assert_eq!(tray_colour(&sim.snapshot.status), TrayColour::Green);
        sim.apply(UiCommand::ToggleMute);
        assert!(sim.snapshot.muted);
        assert_eq!(tray_colour(&sim.snapshot.status), TrayColour::Red);
        run(&mut sim, 1.0);
        assert_eq!(tray_colour(&sim.snapshot.status), TrayColour::Red);
        assert!(!sim.snapshot.stats.gate_open, "muted: gate closed");
        sim.apply(UiCommand::ToggleMute);
        run(&mut sim, 40.0); // into the 4 s problem window (42..46 s)
        assert_eq!(tray_colour(&sim.snapshot.status), TrayColour::Orange);
        run(&mut sim, 5.0);
        assert_eq!(tray_colour(&sim.snapshot.status), TrayColour::Green);
        assert!(sim.snapshot.stats.packets_received > 0);
    }

    #[test]
    fn mock_pairing_flow() {
        let mut sim = MockSim::new(false);
        run(&mut sim, 11.0);
        assert_eq!(sim.snapshot.status, EngineStatus::Searching);
        assert!(sim.snapshot.firewall_suspected);
        sim.apply(UiCommand::AddFirewallRule);
        assert!(!sim.snapshot.firewall_suspected);

        sim.apply(UiCommand::StartPairing);
        run(&mut sim, 1.0);
        assert!(matches!(
            sim.snapshot.pairing,
            PairingState::Waiting {
                seconds_left: 59..=60
            }
        ));
        run(&mut sim, 1.5);
        let prompt = sim.snapshot.pairing_prompt().cloned().unwrap();
        assert_eq!(prompt.code_text(), "4821");
        assert_eq!(prompt.peer_name, MOCK_PEER);

        // Cancel, then pair for real.
        sim.apply(UiCommand::ConfirmPairing(false));
        assert_eq!(sim.snapshot.pairing, PairingState::Idle);
        assert!(sim.drain_events().is_empty());
        sim.apply(UiCommand::StartPairing);
        run(&mut sim, 2.5);
        sim.apply(UiCommand::ConfirmPairing(true));
        let events = sim.drain_events();
        assert!(matches!(&events[..], [EngineEvent::Paired(p)] if p.display_name == MOCK_PEER));
        run(&mut sim, 3.0);
        assert_eq!(tray_colour(&sim.snapshot.status), TrayColour::Green);

        sim.apply(UiCommand::ForgetPairing);
        run(&mut sim, 1.0);
        assert_eq!(sim.snapshot.status, EngineStatus::Searching);
    }

    #[test]
    fn mock_pairing_times_out() {
        let mut sim = MockSim::new(false);
        sim.apply(UiCommand::StartPairing);
        run(&mut sim, 63.0);
        assert!(matches!(sim.snapshot.pairing, PairingState::Failed(_)));
    }

    #[test]
    fn mock_records_settings() {
        let mut sim = MockSim::new(true);
        sim.apply(UiCommand::SetVolume(1.5));
        sim.apply(UiCommand::SetSensitivity(-0.5));
        sim.apply(UiCommand::SetLowLatency(true));
        sim.apply(UiCommand::SetAutostart(true));
        assert_eq!((sim.volume, sim.sensitivity), (1.5, -0.5));
        assert!(sim.low_latency && sim.autostart && sim.snapshot.stats.exclusive_mode);
        assert!(matches!(&sim.drain_events()[..], [EngineEvent::Notice(_)]));
        assert_eq!(sim.log.len(), 4);
    }

    #[test]
    fn mock_engine_thread() {
        let engine = MockEngine::start(true);
        assert!(!engine.snapshot().capture_devices.is_empty());
        engine.send(UiCommand::ToggleMute);
        engine.send(UiCommand::SetVolume(0.3));
        // Wait (bounded) for the thread to pick the commands up.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !engine.snapshot().muted && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(engine.snapshot().muted);
        engine.send(UiCommand::Quit);
        let sim = engine.finish();
        assert!(sim.quit);
        assert_eq!(
            sim.log,
            vec![
                UiCommand::ToggleMute,
                UiCommand::SetVolume(0.3),
                UiCommand::Quit
            ]
        );
    }

    #[test]
    fn round_trip_view_texts() {
        assert!(RoundTripView::Idle.status_text().is_none());
        assert!(RoundTripView::Waiting.busy());
        assert!(RoundTripView::Running(0.5).busy());
        assert!(RoundTripView::Running(0.5)
            .status_text()
            .unwrap()
            .contains("50 %"));
        let f = RoundTripView::Failed("Andere pc staat dit niet toe".into());
        assert!(!f.busy());
        assert_eq!(
            f.status_text().unwrap(),
            "Meting mislukt: Andere pc staat dit niet toe"
        );
        assert_eq!(UiSnapshot::default().round_trip, RoundTripView::Idle);
    }

    #[test]
    fn no_sound_is_a_problem_even_while_connected() {
        use crate::link::LinkStatus::*;
        let st = |link, audio, mismatch: Option<&str>, notice| {
            engine_status(
                link,
                "PC",
                20.0,
                false,
                audio,
                mismatch.map(Into::into),
                notice,
            )
        };
        let EngineStatus::Problem(text) = st(Connected, Some("Capture: weg"), None, None) else {
            panic!("connected without sound must not look fine");
        };
        assert!(text.contains("microfoon") && text.contains("weg"), "{text}");
        assert!(audio_error_text("Render: x").contains("koptelefoon"));
        let blocked = "Capture: Access is denied. (0x80070005)";
        assert!(mic_blocked(blocked) && audio_error_text(blocked).contains("privacy"));
        assert!(!mic_blocked("Render: Access is denied. (0x80070005)"));
        assert!(!mic_blocked("Capture: (0x88890004)"));
        // Without an audio problem: as before.
        assert!(matches!(
            st(Connected, None, Some("versie"), Some("melding")),
            EngineStatus::Connected { .. }
        ));
        assert_eq!(
            st(Searching, None, Some("versie"), Some("melding")),
            EngineStatus::Problem("versie".into())
        );
        assert_eq!(
            st(Searching, None, None, Some("melding")),
            EngineStatus::Problem("melding".into())
        );
        assert_eq!(st(Searching, None, None, None), EngineStatus::Searching);
    }

    #[test]
    fn pairing_counts_down() {
        use std::time::Duration;
        let left = |ms| pairing_seconds_left(Duration::from_millis(ms));
        assert_eq!(
            (left(0), left(1), left(1_000), left(30_500)),
            (60, 60, 59, 30)
        );
        assert_eq!((left(59_900), left(60_000), left(99_000)), (1, 1, 1));
    }

    #[test]
    fn says_why_the_other_person_is_silent() {
        let view = |muted, no_sound| RemoteView {
            state: crate::remote::RemoteState {
                muted,
                no_sound,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(view(false, false).silence_reason(), None);
        assert!(view(true, false)
            .silence_reason()
            .unwrap()
            .contains("gedempt"));
        // Broken sound explains more than the mute switch.
        assert!(view(true, true)
            .silence_reason()
            .unwrap()
            .contains("geen geluid"));
    }

    #[test]
    fn device_drop_down_text() {
        let list = [AudioDevice::new("a", "Arctis Nova 5")];
        assert_eq!(device_text(&None, &list, ""), "Windows-standaard");
        assert_eq!(
            device_text(&None, &list, "Arctis Nova 5"),
            "Windows-standaard (Arctis Nova 5)"
        );
        assert_eq!(device_text(&Some("a".into()), &list, "x"), "Arctis Nova 5");
        assert!(device_text(&Some("b".into()), &list, "x").starts_with("Niet aangesloten"));
    }
}
