//! The Windows tray app: glues the UI, the engine, the config file and the
//! platform pieces together.
//!
//! ```text
//! main thread    : ui::run_ui (tray, hotkey, settings window)
//!                    │ UiCommand            ▲ UiSnapshot / EngineEvent
//!                    ▼                      │
//! control thread : this module's loop (10 Hz) ── Engine (net + audio threads)
//!                  + device/power watchers, audio restart, firewall, autostart
//! ```
//!
//! The control thread is the only place that touches the engine's
//! non-realtime API; the UI never blocks on it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::backend::{DeviceEntry, WasapiBackend};
use crate::audio::wasapi::ComGuard;
use crate::audio::wasapi::Direction;
use crate::compare::{self, Comparison, Helper};
use crate::config::{self, encode_hex32, PairedPeer};
use crate::crypto::{fingerprint, DpapiKeyStore, Identity};
use crate::engine::{Engine, EngineConfig, EngineState, Meter, PairingUi};
use crate::link::LinkStatus;
use crate::measure;
use crate::platform::device_notify::{DeviceEvent, DeviceWatcher};
use crate::platform::instance::{notify_existing, SingleInstance};
use crate::platform::net::beacon_targets;
use crate::platform::power::{SystemEvent, SystemWatcher};
use crate::platform::{autostart, crash, firewall};
use crate::protocol::{Fingerprint, PROTOCOL_VERSION};
use crate::remote::{self, RemoteDevices, RemoteLevels, RemoteMsg, RemoteState, RemoteStats};
use crate::tally::Tally;
use crate::ui_model::{
    self, engine_link, AudioDevice, CompareView, EngineEvent, EngineSide, EngineStats,
    PairingPrompt, PairingState, RemoteView, RoundTripView, UiCommand, UiSnapshot,
};

/// Wait this long after the last power/IP event before reconnecting.
const NETWORK_DEBOUNCE: Duration = Duration::from_millis(500);
/// Reopen audio devices at most this often (spec: max 1x per second).
const AUDIO_RETRY: Duration = Duration::from_secs(1);

fn devices(list: Vec<DeviceEntry>) -> Vec<AudioDevice> {
    list.into_iter()
        .map(|d| AudioDevice::new(d.id, d.name))
        .collect()
}

fn peer_name(fp: Option<Fingerprint>) -> String {
    fp.map(|f| format!("PC {}", &f.to_string()[..6]))
        .unwrap_or_else(|| "andere pc".into())
}

/// Name of an open stream's device, or "".
fn open_name(info: &Option<crate::audio::backend::StreamInfo>) -> &str {
    info.as_ref().map_or("", |i| i.name.as_str())
}

/// An instance that is just closing (update, quick restart) still holds the
/// port for a moment.
fn wait_for_port(addr: std::net::SocketAddr) -> Result<(), String> {
    let mut tries = 0;
    loop {
        match std::net::UdpSocket::bind(addr) {
            Ok(_) => return Ok(()),
            Err(_) if tries < 50 => {
                tries += 1;
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                return Err(format!(
                    "UDP-poort {} is niet vrij ({e}). Waarschijnlijk gebruikt een ander \
                     programma die poort, of draait LocalVoice al onder een andere \
                     Windows-gebruiker. Sluit dat, of start de pc opnieuw op.",
                    addr.port()
                ))
            }
        }
    }
}

/// Entry point for the tray app. Returns when the user chooses "Afsluiten".
/// `after_crash`: started by a crashed instance that is still closing.
pub fn run(after_crash: bool) -> Result<(), String> {
    let mut instance = SingleInstance::acquire();
    for _ in 0..50 {
        if instance.is_ok() || !after_crash {
            break;
        }
        thread::sleep(Duration::from_millis(100));
        instance = SingleInstance::acquire();
    }
    let instance = match instance {
        Ok(i) => i,
        Err(_) => {
            // Already running: bring that one to the front and leave.
            notify_existing();
            return Ok(());
        }
    };

    let _ = crate::logfile::init(&config::default_dir().join("localvoice.log"));
    crash::install();
    if after_crash {
        crate::logfile::line("Opnieuw gestart na een crash");
    }

    let config_path = config::default_path();
    let cfg = config::load(&config_path);
    if cfg.start_with_windows {
        let _ = autostart::refresh();
    }
    let keystore = DpapiKeyStore::new(config::default_dir().join("identity.key"));
    let identity =
        Identity::load_or_generate(&keystore).map_err(|e| format!("sleutel laden mislukt: {e}"))?;

    let backend = WasapiBackend {
        capture_device: cfg.capture_device.clone(),
        render_device: cfg.render_device.clone(),
        low_latency: cfg.low_latency_mode,
        experiments: cfg.experiments,
        ..Default::default()
    };
    let paired = cfg.paired_peer.as_ref().and_then(|p| p.public_key());
    let engine_cfg = EngineConfig {
        volume: cfg.volume,
        sensitivity: cfg.sensitivity,
        ..EngineConfig::app(paired)
    };
    crate::logfile::line(format!(
        "LocalVoice {} gestart (lage latency: {}, gekoppeld: {})",
        crate::VERSION,
        if cfg.low_latency_mode { "aan" } else { "uit" },
        if paired.is_some() { "ja" } else { "nee" },
    ));
    crate::logfile::line(format!("Experimenten: {}", cfg.experiments.summary()));
    match crate::platform::throttling::disable_power_throttling() {
        Ok(msg) => crate::logfile::line(msg),
        Err(e) => crate::logfile::line(e),
    }
    wait_for_port(engine_cfg.bind)?;
    let engine = Engine::start_with(engine_cfg, identity, &backend, cfg.experiments)?;
    engine.set_high_pass(cfg.high_pass);
    engine.set_beacon_targets(beacon_targets());
    log_devices(&engine.state());

    let (capture, render) = WasapiBackend::list_devices();
    let local = LocalSettings {
        allow_remote: cfg.allow_remote_control,
        volume: cfg.volume,
        sensitivity: cfg.sensitivity,
        low_latency: cfg.low_latency_mode,
        high_pass: cfg.high_pass,
    };
    let lists = (capture.clone(), render.clone());
    let initial = UiSnapshot {
        capture_devices: devices(capture),
        render_devices: devices(render),
        ..UiSnapshot::default()
    };
    let (link, side) = engine_link(initial);

    let quit = Arc::new(AtomicBool::new(false));
    // Started a second time (double click on the exe): that process signals
    // us and exits; we show the settings window.
    let show = {
        let (quit, events) = (quit.clone(), side.event_sender());
        thread::Builder::new()
            .name("show-request".into())
            .spawn(move || {
                while !quit.load(Ordering::Relaxed) {
                    if instance.wait_show_request(Duration::from_millis(500)) {
                        let _ = events.send(EngineEvent::ShowWindow);
                    }
                }
            })
            .map_err(|e| e.to_string())?
    };
    let control = {
        let quit = quit.clone();
        thread::Builder::new()
            .name("control".into())
            .spawn(move || Control::new(engine, backend, side, paired, local, lists).run(&quit))
            .map_err(|e| e.to_string())?
    };

    let ui_result = crate::ui::run_ui(link, config_path);
    quit.store(true, Ordering::Relaxed);
    let _ = control.join();
    let _ = show.join();
    ui_result.map_err(|e| format!("{e:?}"))
}

/// Status text when a LocalVoice with another protocol version is heard.
fn version_mismatch_text(theirs: u8) -> String {
    let which = if theirs < PROTOCOL_VERSION {
        "een oudere"
    } else {
        "een nieuwere"
    };
    format!(
        "Andere pc heeft {which} versie van LocalVoice en kan niet verbinden. \
         Zet op beide pc's dezelfde versie (deze: {}).",
        crate::VERSION
    )
}

/// Logs which devices the engine actually opened.
fn log_devices(st: &EngineState) {
    for (label, info) in [("Microfoon", &st.capture), ("Uitvoer", &st.render)] {
        if let Some(i) = info {
            crate::logfile::line(i.describe(label).replace('\n', " |"));
            if let Some(n) = &i.notice {
                crate::logfile::line(format!("  melding: {n}"));
            }
        }
    }
}

/// Counters whose changes are logged (never from the audio threads).
#[derive(Default, Clone, Copy, PartialEq)]
struct Watched {
    underruns: u64,
    concealed: u64,
    late: u64,
    skipped: u64,
    stalled: u64,
    headroom_ms: u32,
}

struct Control {
    engine: Engine,
    watched: Watched,
    last_link: Option<LinkStatus>,
    last_notice: Option<String>,
    last_minute: Instant,
    /// This conversation so far, and when it was last updated.
    tally: Tally,
    tally_at: Instant,
    backend: WasapiBackend,
    side: EngineSide,
    last_paired: Option<[u8; 32]>,
    last_audio_try: Instant,
    network_event_at: Option<Instant>,
    /// Our own settings as the other PC should see them (mirrors config).
    local: LocalSettings,
    /// Our device lists (WASAPI), cached.
    lists: (Vec<DeviceEntry>, Vec<DeviceEntry>),
    remote: Option<RemoteView>,
    last_state_sent: Instant,
    devices_sent_at: Option<Instant>,
    /// "Rondetijd meten" started here, while it runs.
    initiator: Option<measure::Initiator>,
    /// "Automatisch vergelijken" started here / measuring for the other PC.
    comparison: Option<Comparison>,
    helper: Option<Helper>,
    measure_id: u32,
    /// Last state shown, to log "Meting bezig" on/off once.
    measuring_here: bool,
    /// Latest level-meter reading (taken once per tick in `publish`).
    meter: Meter,
    /// The other PC shows our level meter until then (`WatchLevels`).
    levels_wanted_until: Option<Instant>,
    /// Its level meter, and when it arrived.
    remote_levels: Option<(RemoteLevels, Instant)>,
    /// When we last asked the other PC for its levels.
    watch_sent_at: Option<Instant>,
    /// Logged "other protocol version" state.
    version_mismatch: Option<u8>,
    /// Windows names of this PC and (stored or received) of the paired one.
    my_name: String,
    their_name: Option<String>,
    /// When "Koppelen…" was clicked last, for the countdown.
    pairing_since: Instant,
}

/// The settings the other PC can see and change (M9).
struct LocalSettings {
    allow_remote: bool,
    volume: f32,
    sensitivity: f32,
    low_latency: bool,
    high_pass: bool,
}

/// The other PC's fast levels count as current for this long.
const REMOTE_LEVELS_FRESH: Duration = Duration::from_secs(1);
/// Ask the other PC for its levels at most this often.
const WATCH_EVERY: Duration = Duration::from_secs(1);

const REMOTE_STATE_EVERY: Duration = Duration::from_secs(1);
const REMOTE_DEVICES_EVERY: Duration = Duration::from_secs(15);

impl Control {
    fn new(
        engine: Engine,
        backend: WasapiBackend,
        side: EngineSide,
        paired: Option<[u8; 32]>,
        local: LocalSettings,
        lists: (Vec<DeviceEntry>, Vec<DeviceEntry>),
    ) -> Self {
        Control {
            local,
            lists,
            remote: None,
            last_state_sent: Instant::now(),
            devices_sent_at: None,
            initiator: None,
            comparison: None,
            helper: None,
            measure_id: 0,
            measuring_here: false,
            meter: Meter::default(),
            levels_wanted_until: None,
            remote_levels: None,
            watch_sent_at: None,
            version_mismatch: None,
            my_name: remote::clean_name(&std::env::var("COMPUTERNAME").unwrap_or_default()),
            their_name: None,
            pairing_since: Instant::now(),
            engine,
            watched: Watched::default(),
            last_link: None,
            last_notice: None,
            last_minute: Instant::now(),
            tally: Tally::default(),
            tally_at: Instant::now(),
            backend,
            side,
            last_paired: paired,
            last_audio_try: Instant::now(),
            network_event_at: None,
        }
    }

    fn run(mut self, quit: &AtomicBool) {
        // COM for the device watcher callbacks registered from this thread.
        let _com = ComGuard::new();
        let (dev_tx, dev_rx) = mpsc::channel::<DeviceEvent>();
        let _watcher = DeviceWatcher::with_channel(dev_tx).ok();
        // Set when a device event concerns a device we actually use.
        let mut device_changed = false;
        let (sys_tx, sys_rx) = mpsc::channel::<SystemEvent>();
        let _system = SystemWatcher::with_channel(sys_tx).ok();

        while !quit.load(Ordering::Relaxed) {
            while let Ok(cmd) = self.side.commands.try_recv() {
                if matches!(cmd, UiCommand::Quit) {
                    quit.store(true, Ordering::Relaxed);
                    break;
                }
                self.on_command(cmd);
            }

            // Sleep/resume and IP changes come in bursts: debounce.
            while let Ok(ev) = sys_rx.try_recv() {
                if !matches!(ev, SystemEvent::Suspending) {
                    self.network_event_at = Some(Instant::now());
                }
            }
            if self
                .network_event_at
                .is_some_and(|t| t.elapsed() >= NETWORK_DEBOUNCE)
            {
                self.network_event_at = None;
                self.engine.set_beacon_targets(beacon_targets());
                self.engine.network_changed();
            }

            // Only events about the devices we use (or should use) count:
            // Windows and headset software send many unrelated ones.
            let mut list_changed = false;
            while let Ok(ev) = dev_rx.try_recv() {
                list_changed = true;
                if let Some(why) = self.device_event_matters(&ev) {
                    crate::logfile::line(format!("Apparaatwijziging: {why}"));
                    device_changed = true;
                }
            }
            if list_changed && !device_changed {
                self.refresh_device_lists();
            }
            let died = !self.engine.audio_alive();
            if (device_changed || died) && self.last_audio_try.elapsed() >= AUDIO_RETRY {
                // Retried every second while a device is missing: only log
                // that a running stream stopped, not every attempt.
                if died && self.engine.state().audio_error.is_none() {
                    crate::logfile::line(format!(
                        "Audio-stream gestopt: {}",
                        self.backend
                            .last_error()
                            .unwrap_or_else(|| "onbekend".into())
                    ));
                }
                device_changed = false;
                self.restart_audio();
                self.refresh_device_lists();
            }

            self.publish();
            self.remote_tick();
            self.measure_tick();
            self.compare_tick();
            thread::sleep(Duration::from_millis(100));
        }
        self.close_tally();
        let helping = self.helper.take().map(|h| h.initiator);
        for mut init in self.initiator.take().into_iter().chain(helping) {
            init.cancel(&self.engine);
        }
        self.engine.stop();
    }

    /// Why a device event should reopen our streams, or `None` to ignore it.
    fn device_event_matters(&self, ev: &DeviceEvent) -> Option<String> {
        let st = self.engine.state();
        let current = |info: &Option<crate::audio::backend::StreamInfo>| {
            info.as_ref()
                .map(|i| i.device_id.clone())
                .unwrap_or_default()
        };
        let (cap_now, ren_now) = (current(&st.capture), current(&st.render));
        match ev {
            DeviceEvent::DefaultChanged { flow, device_id } => {
                let (configured, now) = match flow {
                    Direction::Capture => (&self.backend.capture_device, &cap_now),
                    Direction::Render => (&self.backend.render_device, &ren_now),
                };
                // Only when we follow the Windows default and it really moved.
                (configured.is_none() && device_id.as_deref() != Some(now.as_str()))
                    .then(|| format!("Windows-standaard voor {flow:?} gewijzigd"))
            }
            DeviceEvent::StateChanged { device_id, state } => (device_id == &cap_now
                || device_id == &ren_now)
                .then(|| format!("gebruikt apparaat veranderde van status ({state})")),
            DeviceEvent::Removed { device_id } => (device_id == &cap_now || device_id == &ren_now)
                .then(|| "gebruikt apparaat verwijderd".to_string()),
            DeviceEvent::Added { device_id } => {
                // A chosen device that was missing came back.
                let wanted = [&self.backend.capture_device, &self.backend.render_device];
                wanted
                    .iter()
                    .any(|w| w.as_deref() == Some(device_id.as_str()))
                    .then(|| "gekozen apparaat weer aangesloten".to_string())
            }
        }
    }

    fn refresh_device_lists(&mut self) {
        self.lists = WasapiBackend::list_devices();
        let (c, r) = (devices(self.lists.0.clone()), devices(self.lists.1.clone()));
        self.side.update(|s| {
            s.capture_devices = c;
            s.render_devices = r;
        });
        self.devices_sent_at = None; // tell the other PC on the next tick
    }

    /// Remote settings (M9): exchange state with the other PC, apply its
    /// changes if allowed. Runs on the control thread at 10 Hz.
    fn remote_tick(&mut self) {
        let st = self.engine.state();
        if st.link != LinkStatus::Connected {
            while self.engine.poll_control().is_some() {}
            self.devices_sent_at = None;
            self.levels_wanted_until = None;
            self.remote_levels = None;
            if self.remote.take().is_some() {
                self.side.update(|s| s.remote = None);
            }
            return;
        }
        while let Some(body) = self.engine.poll_control() {
            let Some(msg) = remote::decode(&body) else {
                continue;
            };
            // Round-trip measurement (both roles).
            // Our own comparison asked for it: that is permission enough.
            let helping = self.helper.as_mut().map(|h| &mut h.initiator);
            if measure::dispatch(
                &self.engine,
                self.local.allow_remote || self.comparison.is_some(),
                helping.or(self.initiator.as_mut()),
                &msg,
            ) {
                continue;
            }
            match msg {
                RemoteMsg::State { state } => {
                    if !state.name.is_empty() && self.their_name.as_ref() != Some(&state.name) {
                        self.their_name = Some(state.name.clone());
                        self.side.emit(EngineEvent::PeerName(state.name.clone()));
                    }
                    self.remote.get_or_insert_with(Default::default).state = state
                }
                RemoteMsg::Devices { devices } => {
                    self.remote.get_or_insert_with(Default::default).devices = devices
                }
                RemoteMsg::RequestDevices => self.devices_sent_at = None,
                RemoteMsg::Set { change } => {
                    if let Some(why) = measure::set_blocked(&self.engine) {
                        crate::logfile::line(format!(
                            "Wijziging door andere pc geweigerd ({why}): {change:?}"
                        ));
                    } else if self.local.allow_remote {
                        crate::logfile::line(format!("Wijziging door andere pc: {change:?}"));
                        self.side.emit(EngineEvent::RemoteSet(change));
                    } else {
                        crate::logfile::line(format!(
                            "Wijziging door andere pc geweigerd (niet toegestaan): {change:?}"
                        ));
                    }
                }
                RemoteMsg::WatchLevels => {
                    self.levels_wanted_until = Some(Instant::now() + remote::WATCH_LEVELS_FOR)
                }
                RemoteMsg::Levels { levels } => self.remote_levels = Some((levels, Instant::now())),
                RemoteMsg::MeasureAsk { id } => {
                    let free = !self.measuring();
                    self.helper = Helper::start(&self.engine, self.local.allow_remote && free, id)
                        .or(self.helper.take());
                }
                RemoteMsg::MeasureResult {
                    id,
                    ms,
                    spread_ms,
                    reliable,
                    declined,
                } => {
                    if let Some(c) = &mut self.comparison {
                        c.on_result(
                            id,
                            compare::Measured {
                                ms: ms.map(f64::from),
                                spread_ms: f64::from(spread_ms),
                                reliable,
                                declined,
                            },
                        );
                    }
                }
                RemoteMsg::MeasureStart { .. }
                | RemoteMsg::MeasureReply { .. }
                | RemoteMsg::MeasureStop { .. } => {}
            }
        }
        // The other PC shows our level meter: one reading per tick (10 Hz).
        if self.levels_wanted_until.is_some_and(|t| Instant::now() < t) {
            let m = self.meter;
            let levels = RemoteLevels {
                level_db: m.level_db,
                threshold_db: m.threshold_db,
                floor_db: m.floor_db,
                open: m.open,
            };
            if let Some(body) = remote::encode(&RemoteMsg::Levels { levels }) {
                self.engine.send_control(body);
            }
        }
        if self.last_state_sent.elapsed() >= REMOTE_STATE_EVERY {
            self.last_state_sent = Instant::now();
            let snap = self.engine.snapshot();
            let total = snap.received + snap.concealed;
            let state = RemoteState {
                allow_remote: self.local.allow_remote,
                volume: self.local.volume,
                sensitivity: self.local.sensitivity,
                low_latency: self.local.low_latency,
                capture_device: self.backend.capture_device.clone(),
                render_device: self.backend.render_device.clone(),
                stats: RemoteStats {
                    latency_ms: snap.latency_ms(),
                    gate_open: self.meter.open,
                    mic_db: self.meter.level_db,
                    floor_db: self.meter.floor_db,
                    threshold_db: self.meter.threshold_db,
                    underruns: snap.underruns,
                    loss_percent: if total > 0 {
                        snap.concealed as f32 * 100.0 / total as f32
                    } else {
                        0.0
                    },
                    exclusive: st
                        .capture
                        .as_ref()
                        .is_some_and(|i| i.low_latency && i.period_frames == i.buffer_frames),
                    capture_period_ms: st.capture.as_ref().map_or(0.0, |i| i.period_ms()),
                    render_period_ms: st.render.as_ref().map_or(0.0, |i| i.period_ms()),
                },
                experiments: self.engine.experiments().summary(),
                measuring: self.engine.remote_measure_active(),
                version: crate::VERSION.to_string(),
                high_pass: self.local.high_pass,
                name: self.my_name.clone(),
                muted: st.muted,
                no_sound: st.audio_error.is_some(),
                mic_name: remote::open_name(open_name(&st.capture)),
                out_name: remote::open_name(open_name(&st.render)),
            };
            if let Some(body) = remote::encode(&RemoteMsg::State { state }) {
                self.engine.send_control(body);
            }
        }
        if self
            .devices_sent_at
            .is_none_or(|t| t.elapsed() >= REMOTE_DEVICES_EVERY)
        {
            self.devices_sent_at = Some(Instant::now());
            let pairs = |l: &[DeviceEntry]| {
                l.iter()
                    .map(|d| (d.id.clone(), d.name.clone()))
                    .collect::<Vec<_>>()
            };
            let devices = RemoteDevices::fitting(pairs(&self.lists.0), pairs(&self.lists.1));
            if let Some(body) = remote::encode(&RemoteMsg::Devices { devices }) {
                self.engine.send_control(body);
            }
        }
        let fresh = self
            .remote_levels
            .filter(|(_, at)| at.elapsed() < REMOTE_LEVELS_FRESH)
            .map(|(l, _)| l);
        if let Some(r) = self.remote.as_mut() {
            r.levels = fresh;
        }
        let view = self.remote.clone();
        self.side.update(|s| s.remote = view);
    }

    /// Some measurement started here or done for the other PC is running.
    fn measuring(&self) -> bool {
        self.initiator.is_some() || self.comparison.is_some() || self.helper.is_some()
    }

    fn apply_experiments(&mut self, e: crate::experiments::Experiments) {
        self.close_tally();
        crate::logfile::line(format!("Experimenten: {}", e.summary()));
        self.engine.set_experiments(e);
        self.backend.experiments = e;
        self.restart_audio();
    }

    /// "Automatisch vergelijken" pressed.
    fn start_comparison(&mut self) {
        if self.measuring() {
            return;
        }
        let st = self.engine.state();
        let fail = |why: &str| CompareView::Failed(why.into());
        let view = match (&st.render, &self.remote) {
            _ if st.link != LinkStatus::Connected => fail("niet verbonden"),
            (None, _) => fail("geen koptelefoon geopend"),
            (_, Some(r)) if !r.state.allow_remote => fail(measure::DECLINED),
            (Some(out), _) => {
                let remote_ms = self.engine.snapshot().remote_period_ms;
                let setup = compare::Setup {
                    render_exclusive: out.low_latency && out.period_frames == out.buffer_frames,
                    render_period: out.period_frames as usize,
                    remote_period: (remote_ms * 48.0).round() as usize,
                };
                let now = Instant::now();
                self.measure_id = self.measure_id.wrapping_add(100);
                self.comparison = Comparison::new(
                    self.backend.experiments,
                    &setup,
                    compare::SETTLE,
                    self.measure_id,
                );
                match &self.comparison {
                    Some(c) => {
                        crate::logfile::line(format!("Automatisch vergelijken: start ({setup:?})"));
                        CompareView::Running(c.status(now))
                    }
                    None => fail("op deze pc valt er met de experimenten niets te winnen"),
                }
            }
        };
        self.side.update(|s| s.compare = view);
    }

    /// Ends a running comparison and puts the user's experiments back.
    fn stop_comparison(&mut self, view: CompareView) {
        if let Some(c) = self.comparison.take() {
            self.apply_experiments(c.original);
            self.side.update(|s| s.compare = view);
        }
    }

    fn compare_tick(&mut self) {
        if let Some(h) = &mut self.helper {
            if !h.poll(&self.engine) {
                self.helper = None;
            }
        }
        let Some(c) = &mut self.comparison else {
            return;
        };
        let snap = self.engine.snapshot();
        let health = compare::Health {
            connected: self.engine.state().link == LinkStatus::Connected,
            glitches: snap.underruns + snap.concealed,
            delays_ms: [
                snap.latency_ms(),
                self.remote
                    .as_ref()
                    .map_or(0.0, |r| r.state.stats.latency_ms),
            ],
        };
        let now = Instant::now();
        match c.poll(now, health) {
            compare::Action::Nothing => {}
            compare::Action::Apply(e) => self.apply_experiments(e),
            compare::Action::Ask(id) => compare::send_ask(&self.engine, id),
            compare::Action::Finished(o) => {
                crate::logfile::line(o.report());
                return self.stop_comparison(CompareView::Done(o));
            }
            compare::Action::Failed(why) => {
                crate::logfile::line(format!("Automatisch vergelijken gestopt: {why}"));
                return self.stop_comparison(CompareView::Failed(why));
            }
        }
        if let Some(c) = &self.comparison {
            let status = c.status(now);
            self.side
                .update(|s| s.compare = CompareView::Running(status));
        }
    }

    /// "Rondetijd meten" pressed in the window.
    fn start_measurement(&mut self) {
        if self.measuring() {
            return;
        }
        let fail = |why: &str| RoundTripView::Failed(why.to_string());
        let view = if self.engine.state().link != LinkStatus::Connected {
            fail("niet verbonden")
        } else if !self.remote.as_ref().is_some_and(|r| r.state.allow_remote) {
            fail(measure::DECLINED)
        } else {
            self.measure_id = self.measure_id.wrapping_add(1);
            self.initiator = Some(measure::Initiator::start(&self.engine, self.measure_id));
            RoundTripView::Waiting
        };
        self.side.update(|s| s.round_trip = view);
    }

    /// Advances a running measurement and shows its progress / result.
    fn measure_tick(&mut self) {
        let Some(init) = self.initiator.as_mut() else {
            return;
        };
        let view = match init.poll(&self.engine) {
            measure::Progress::Waiting => RoundTripView::Waiting,
            measure::Progress::Running(f) => RoundTripView::Running(f),
            measure::Progress::Failed(why) => {
                self.initiator = None;
                RoundTripView::Failed(why)
            }
            measure::Progress::Finished(r) => {
                self.initiator = None;
                let theirs = self
                    .remote
                    .as_ref()
                    .map(|v| v.state.experiments.clone())
                    .filter(|e| !e.is_empty())
                    .unwrap_or_else(|| "onbekend".into());
                let mine = self.engine.experiments().summary();
                let report = format!(
                    "{}\nPer chirp: {}\nExperimenten deze pc: {mine}\nExperimenten andere pc: {theirs}",
                    r.line(),
                    r.details()
                );
                crate::logfile::line(format!(
                    "{} | experimenten deze pc: {mine} | andere pc: {theirs}",
                    r.line()
                ));
                RoundTripView::Done {
                    line: r.line(),
                    tip: r.tip().map(str::to_string),
                    report,
                }
            }
        };
        self.side.update(|s| s.round_trip = view);
    }

    fn restart_audio(&mut self) {
        self.last_audio_try = Instant::now();
        self.backend.clear_error();
        let before = self.engine.state().audio_error;
        match self.engine.restart_audio(&self.backend) {
            Ok(()) => {
                crate::logfile::line("Audio-apparaten (opnieuw) geopend");
                log_devices(&self.engine.state());
                let st = self.engine.state();
                let notice = [
                    st.capture.and_then(|i| i.notice),
                    st.render.and_then(|i| i.notice),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
                self.engine
                    .set_notice((!notice.is_empty()).then(|| notice.join(" ")));
            }
            Err(e) => {
                // The state carries the error for the window and the tray.
                if before.as_deref() != Some(e.as_str()) {
                    crate::logfile::line(format!("Audio openen mislukt: {e}"));
                }
            }
        }
    }

    fn on_command(&mut self, cmd: UiCommand) {
        if matches!(
            cmd,
            UiCommand::SetExperiments(_)
                | UiCommand::SetDevices { .. }
                | UiCommand::SetLowLatency(_)
        ) {
            // Would change what is being compared.
            self.stop_comparison(CompareView::Failed("instellingen gewijzigd".into()));
        }
        match cmd {
            UiCommand::ToggleMute => {
                self.engine.toggle_mute();
            }
            UiCommand::SetVolume(v) => {
                self.local.volume = v;
                self.engine.set_volume(v);
            }
            UiCommand::SetSensitivity(s) => {
                self.local.sensitivity = s;
                self.engine.set_sensitivity(s);
            }
            UiCommand::SetDevices { capture, render } => {
                self.backend.capture_device = capture;
                self.backend.render_device = render;
                self.restart_audio();
            }
            UiCommand::SetLowLatency(on) => {
                self.backend.low_latency = on;
                self.local.low_latency = on;
                self.restart_audio();
            }
            UiCommand::StartPairing => {
                self.pairing_since = Instant::now();
                self.engine.start_pairing();
            }
            UiCommand::ConfirmPairing(ok) => self.engine.confirm_pairing(ok),
            UiCommand::ForgetPairing => self.engine.forget_pairing(),
            UiCommand::SetAutostart(on) => {
                let r = if on {
                    autostart::enable()
                } else {
                    autostart::disable()
                };
                if let Err(e) = r {
                    self.side.emit(EngineEvent::Notice(format!(
                        "Autostart instellen mislukt: {e}"
                    )));
                }
            }
            UiCommand::AddFirewallRule => {
                // Blocks until the UAC prompt is answered: run it off-thread.
                let events = self.side.event_sender();
                thread::spawn(move || {
                    let msg = match firewall::add_firewall_rule_elevated(None) {
                        firewall::FirewallOutcome::Added => {
                            "Firewall-regel toegevoegd.".to_string()
                        }
                        firewall::FirewallOutcome::Cancelled => {
                            "Firewall-regel niet toegevoegd (geannuleerd).".to_string()
                        }
                        firewall::FirewallOutcome::Failed(e) => {
                            format!("Firewall-regel toevoegen mislukt: {e}")
                        }
                    };
                    let _ = events.send(EngineEvent::Notice(msg));
                });
            }
            UiCommand::Quit => {}
            UiCommand::SetAllowRemote(on) => {
                self.local.allow_remote = on;
                if !on && self.engine.remote_measure_active() {
                    // Permission withdrawn: close the gate right away.
                    self.engine.end_remote_measure();
                    crate::logfile::line("Rondetijdmeting gestopt: wijzigen op afstand uitgezet");
                }
            }
            UiCommand::SetExperiments(e) => self.apply_experiments(e),
            UiCommand::MeasureRoundTrip => self.start_measurement(),
            UiCommand::StartCompare => self.start_comparison(),
            UiCommand::StopCompare => self.stop_comparison(CompareView::Idle),
            UiCommand::HearSelf(on) => self.engine.hear_self(if on {
                Duration::from_secs(ui_model::HEAR_SELF_S)
            } else {
                Duration::ZERO
            }),
            UiCommand::SetHighPass(on) => {
                crate::logfile::line(format!("Bromfilter: {}", if on { "aan" } else { "uit" }));
                self.local.high_pass = on;
                self.engine.set_high_pass(on);
            }
            UiCommand::WatchRemoteLevels => {
                if self.engine.state().link == LinkStatus::Connected
                    && self
                        .watch_sent_at
                        .is_none_or(|t| t.elapsed() >= WATCH_EVERY)
                {
                    self.watch_sent_at = Some(Instant::now());
                    if let Some(body) = remote::encode(&RemoteMsg::WatchLevels) {
                        self.engine.send_control(body);
                    }
                }
            }
            UiCommand::Remote(change) => {
                crate::logfile::line(format!("Wijziging naar andere pc: {change:?}"));
                if let Some(body) = remote::encode(&RemoteMsg::Set { change }) {
                    self.engine.send_control(body);
                }
            }
        }
    }

    /// Writes the summary of the conversation (or of the part with the
    /// settings used until now) to the log and starts a new one.
    fn close_tally(&mut self) {
        let t = std::mem::take(&mut self.tally);
        if !t.is_short() {
            crate::logfile::line(format!(
                "Gesprek: {} | experimenten: {}",
                t.line(),
                self.backend.experiments.summary()
            ));
            if let Some(line) = t.reserve_line(&self.backend.experiments) {
                crate::logfile::line(line);
            }
            crate::logfile::line(t.stalls_line());
        }
    }

    /// Writes state changes and glitches to the log file, plus a stats
    /// line every minute. Runs on the control thread at 10 Hz.
    fn log_changes(&mut self, st: &EngineState, snap: &crate::engine::Snapshot) {
        let log = crate::logfile::line;
        // At most a second: a night of standby is not a conversation.
        let step = std::mem::replace(&mut self.tally_at, Instant::now())
            .elapsed()
            .min(Duration::from_secs(1));
        if st.link == LinkStatus::Connected {
            let glitches = snap.underruns + snap.concealed;
            let reserve = crate::tally::Reserve {
                now_ms: snap.headroom_ms,
                underruns: snap.underruns,
                forecast: snap.forecast,
            };
            self.tally.add(step, snap.latency_ms(), glitches, reserve);
            self.tally.add_stalls(&self.engine.take_stalls());
        } else {
            self.close_tally();
        }
        if self.last_link != Some(st.link) {
            log(format!(
                "Verbinding: {:?} (pc {})",
                st.link,
                peer_name(st.peer)
            ));
            self.last_link = Some(st.link);
        }
        if st.notice != self.last_notice {
            if let Some(n) = &st.notice {
                log(format!("Melding: {n}"));
            }
            self.last_notice = st.notice.clone();
        }
        let now = Watched {
            underruns: snap.underruns,
            concealed: snap.concealed,
            late: snap.late,
            skipped: snap.skipped,
            stalled: snap.stalled,
            headroom_ms: snap.headroom_ms.round() as u32,
        };
        let was = self.watched;
        if now != was {
            let mut what = Vec::new();
            if now.underruns > was.underruns {
                what.push(format!("underrun x{}", now.underruns - was.underruns));
            }
            if now.concealed > was.concealed {
                what.push(format!("verlies x{}", now.concealed - was.concealed));
            }
            if now.late > was.late {
                what.push(format!("te laat x{}", now.late - was.late));
            }
            if now.skipped > was.skipped {
                what.push(format!("frames weggegooid x{}", now.skipped - was.skipped));
            }
            if now.stalled > was.stalled {
                what.push(format!("stilte ingevoegd x{}", now.stalled - was.stalled));
            }
            if now.headroom_ms != was.headroom_ms {
                what.push(format!(
                    "headroom {} -> {} ms",
                    was.headroom_ms, now.headroom_ms
                ));
            }
            // Counters reset on a new session: only log real increases.
            if !what.is_empty() {
                log(format!("Audio: {} | {}", what.join(", "), snap.line()));
            }
            self.watched = now;
        }
        if self.last_minute.elapsed() >= Duration::from_secs(60) {
            self.last_minute = Instant::now();
            if st.link == LinkStatus::Connected {
                log(format!(
                    "Stats: {} | ontvangen {} | gate: niveau {:.0} dB, ruisvloer {:.0} dB",
                    snap.line(),
                    snap.received,
                    snap.gate_level_db,
                    snap.gate_floor_db
                ));
            }
        }
    }

    /// Copies engine state into the UI snapshot and emits one-shot events.
    fn publish(&mut self) {
        let st: EngineState = self.engine.state();
        let snap = self.engine.snapshot();
        self.meter = self.engine.take_meter();
        self.log_changes(&st, &snap);
        let mismatch = self.engine.version_mismatch();
        if mismatch != self.version_mismatch {
            self.version_mismatch = mismatch;
            if let Some(v) = mismatch {
                crate::logfile::line(format!(
                    "Andere LocalVoice-versie gehoord (protocol {v}, deze pc {PROTOCOL_VERSION})"
                ));
            }
        }
        let measuring_here = self.engine.remote_measure_active();
        if measuring_here != self.measuring_here {
            self.measuring_here = measuring_here;
            crate::logfile::line(if measuring_here {
                "Meting bezig: gate open voor de rondetijdmeting van de andere pc"
            } else {
                "Meting voorbij: gate weer normaal"
            });
        }

        if st.paired_key != self.last_paired {
            self.last_paired = st.paired_key;
            self.their_name = None; // another PC (or none)
            if let Some(key) = st.paired_key {
                let name = peer_name(Some(Fingerprint(fingerprint(&key))));
                self.side.emit(EngineEvent::Paired(PairedPeer {
                    public_key_hex: encode_hex32(&key),
                    display_name: name,
                }));
            }
        }

        let status = crate::ui_model::engine_status(
            st.link,
            self.their_name.as_deref().unwrap_or(&peer_name(st.peer)),
            snap.latency_ms(),
            st.muted,
            st.audio_error.as_deref(),
            mismatch.map(version_mismatch_text),
            st.notice.as_deref(),
        );
        let pairing = match &st.pairing {
            PairingUi::Idle => PairingState::Idle,
            PairingUi::Searching => PairingState::Waiting {
                seconds_left: crate::ui_model::pairing_seconds_left(self.pairing_since.elapsed()),
            },
            PairingUi::Confirm { code, fingerprint } => PairingState::Confirm(PairingPrompt {
                code: *code,
                peer_name: peer_name(Some(*fingerprint)),
            }),
            PairingUi::Expired => {
                PairingState::Failed("Tijd verstreken: de andere pc is niet gevonden.".into())
            }
            PairingUi::Failed(e) => PairingState::Failed(e.clone()),
        };
        let stats = EngineStats {
            latency_ms: snap.latency_ms(),
            buffer_ms: snap.avg_fill_ms,
            trough_ms: snap.trough_ms,
            target_ms: snap.target_ms,
            clock_ppm: snap.ppm,
            effective_ppm: snap.effective_ppm,
            capture_period_ms: st.capture.as_ref().map_or(0.0, |i| i.period_ms()),
            render_period_ms: st.render.as_ref().map_or(0.0, |i| i.period_ms()),
            peer_capture_period_ms: snap.remote_period_ms,
            packets_received: snap.received,
            packets_lost: snap.concealed,
            packets_late: snap.late,
            underruns: snap.underruns,
            skipped_frames: snap.skipped,
            gate_open: self.meter.open,
            noise_floor_db: self.meter.floor_db,
            mic_level_db: self.meter.level_db,
            gate_threshold_db: self.meter.threshold_db,
            headroom_ms: snap.headroom_ms,
            stalled_frames: snap.stalled,
            exclusive_mode: st
                .capture
                .as_ref()
                .is_some_and(|i| i.low_latency && i.period_frames == i.buffer_frames),
            ..EngineStats::default()
        };
        let helping = self.helper.is_some();
        let conversation = (!self.tally.is_short()).then(|| {
            let mut text = self.tally.line();
            if let Some(r) = self.tally.reserve_line(&self.backend.experiments) {
                text.push('\n');
                text.push_str(&r);
            }
            text.push('\n');
            text.push_str(&self.tally.stalls_line());
            text
        });
        let advice = self.tally.advice(&self.backend.experiments);
        let hearing_self = self.engine.hearing_self();
        self.side.update(|s| {
            s.advice = advice;
            s.mic_name = open_name(&st.capture).into();
            s.out_name = open_name(&st.render).into();
            s.status = status;
            s.muted = st.muted;
            s.stats = stats;
            s.pairing = pairing;
            s.firewall_suspected = st.firewall_hint;
            s.mic_blocked = st.audio_error.as_deref().is_some_and(ui_model::mic_blocked);
            s.measuring_here = measuring_here;
            s.helping = helping;
            s.conversation = conversation;
            s.hearing_self = hearing_self;
        });
    }
}
