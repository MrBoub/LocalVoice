//! Windows UI shell (milestone M5): tray icon, global mute hotkey and the
//! settings window. Talks to the engine only through
//! [`crate::ui_model::EngineHandle`].
//!
//! # Event loop design
//!
//! `tray-icon`, `global-hotkey` and `winit`/`eframe` all create hidden Win32
//! windows on the thread that constructs them and only work while *that*
//! thread pumps messages. So everything here lives on the main thread, and
//! at any moment exactly one message pump runs there:
//!
//! ```text
//!            ┌──────────────── run_ui (main thread) ────────────────┐
//!            │                                                      │
//!            ▼                                                      │
//!   Idle pump (window closed)                 Settings open         │
//!   MsgWaitForMultipleObjects(250 ms)  ──►    eframe::run_native    │
//!   + PeekMessage/DispatchMessage   "open"    (winit's GetMessage   │
//!   + Shell::pump()                           loop, App::logic()    │
//!            ▲                                calls Shell::pump())  │
//!            └────────── window closed: run_native returns ─────────┘
//! ```
//!
//! - **Idle** (normal state, no settings window): our own tiny
//!   `MsgWaitForMultipleObjects` loop dispatches the tray/hotkey window
//!   messages and calls [`Shell::pump`] at least every 250 ms. No GPU/GL
//!   context exists, which keeps a game PC's VRAM and GPU queue untouched.
//! - **Settings open**: `eframe::run_native` (with `run_and_return`, the
//!   default) runs winit's loop, which dispatches *all* thread messages, so
//!   tray and hotkey keep working; `App::logic` calls `Shell::pump` each
//!   frame (and at least every 250 ms via `request_repaint_after`). Closing
//!   the window makes `run_native` return and we fall back to the idle pump;
//!   eframe keeps its winit `EventLoop` in a thread-local, so it can be
//!   opened again any number of times. The app never exits because a window
//!   closed: only "Afsluiten" ends `run_ui`.
//!
//! Tray, menu and hotkey events are delivered by the crates' event-handler
//! callbacks (invoked inside `DispatchMessage`, i.e. still on the main
//! thread). The callbacks never touch `Shell`; they only push a
//! [`ShellEvent`] into an mpsc channel and poke egui with `request_repaint`
//! (so a hidden/minimised settings window still runs `logic`). The mute
//! hotkey is latency-critical, so its callback additionally sends
//! `UiCommand::ToggleMute` to the engine directly — mute works within one
//! message dispatch, whatever the UI is doing.
//!
//! State (`Shell`) is owned by an `Rc<RefCell<_>>` shared by the idle loop
//! and the eframe app; both run on the main thread and never re-enter.
//!
//! Engine data comes in by polling `EngineHandle::snapshot()` (a mutex-copied
//! struct, UI side only) and `poll_event()`; commands go out over
//! `std::sync::mpsc`.

mod hotkey;
mod settings;
mod tray;

use crate::config::{self, Config, Hotkey};
use crate::ui_model::{
    self, EngineEvent, EngineHandle, PairingPrompt, PairingState, UiCommand, UiSnapshot,
};
use std::cell::RefCell;
use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How often the shell polls the engine snapshot.
const POLL: Duration = Duration::from_millis(250);
/// Settings changes are written at most this often (slider drags).
const SAVE_DEBOUNCE: Duration = Duration::from_secs(1);
/// How long an engine notice stays in the tray menu.
const NOTICE_TIME: Duration = Duration::from_secs(60);

/// How long a neutral message stays in the window.
const INFO_TIME: Duration = Duration::from_secs(8);

/// Fatal UI start-up errors.
#[derive(Debug)]
pub enum UiError {
    /// The tray icon could not be created (no shell / explorer?).
    Tray(String),
}

impl fmt::Display for UiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UiError::Tray(e) => write!(f, "Tray-icoon kon niet worden gemaakt: {e}"),
        }
    }
}

impl std::error::Error for UiError {}

/// What the tray/menu/hotkey callbacks report to the shell.
#[derive(Debug, Clone)]
pub(crate) enum ShellEvent {
    Menu(String),
    TrayLeftClick,
    HotkeyPressed,
}

/// Cloneable, thread-safe "something happened" signal for the callbacks.
#[derive(Clone)]
pub(crate) struct Waker {
    tx: Sender<ShellEvent>,
    egui: Arc<Mutex<Option<eframe::egui::Context>>>,
}

impl Waker {
    pub(crate) fn send(&self, ev: ShellEvent) {
        let _ = self.tx.send(ev);
        self.repaint();
    }

    fn repaint(&self) {
        if let Some(ctx) = &*self.egui.lock().unwrap_or_else(PoisonError::into_inner) {
            ctx.request_repaint();
        }
    }

    fn set_egui(&self, ctx: Option<eframe::egui::Context>) {
        *self.egui.lock().unwrap_or_else(PoisonError::into_inner) = ctx;
    }
}

/// Run the UI on the current (main) thread until the user chooses
/// "Afsluiten". Loads settings from `config_path` and writes every change
/// back to it; the engine is told about changes via `UiCommand`s.
/// `UiCommand::Quit` is sent before returning.
///
/// Must be called from the thread that runs the process' message loop (the
/// main thread), and only once at a time.
pub fn run_ui(engine: impl EngineHandle + 'static, config_path: PathBuf) -> Result<(), UiError> {
    let config = config::load(&config_path);
    let (ev_tx, ev_rx) = mpsc::channel();
    let waker = Waker {
        tx: ev_tx,
        egui: Arc::new(Mutex::new(None)),
    };

    let mut hotkeys = hotkey::Hotkeys::new();
    if let Err(e) = hotkeys.register(&config.hotkey()) {
        hotkeys.error = Some(e);
    }
    let commands = engine.command_sender();
    install_handlers(&waker, &commands, &hotkeys);

    let snapshot = engine.snapshot();
    let _ = commands.send(UiCommand::SetAllowRemote(config.allow_remote_control));
    let tray = match tray::Tray::new() {
        Ok(t) => t,
        Err(e) => {
            remove_handlers();
            return Err(UiError::Tray(e));
        }
    };
    let shell = Rc::new(RefCell::new(Shell {
        form: settings::Form::default(),
        engine: Box::new(engine),
        commands,
        // Nothing to do without pairing, and Windows tends to hide new tray
        // icons: show the window until that is done.
        open_settings: config.paired_peer.is_none(),
        config,
        config_path,
        dirty_since: None,
        snapshot,
        tray,
        hotkeys,
        events: ev_rx,
        notice: None,
        info: None,
        settings_open: false,
        focus_settings: false,
        settings_error: None,
        quit: false,
        last_prompt: None,
    }));

    loop {
        shell.borrow_mut().pump();
        if shell.borrow().quit {
            break;
        }
        let open = std::mem::take(&mut shell.borrow_mut().open_settings);
        if open {
            run_settings_window(&shell, &waker);
            continue;
        }
        if !idle_wait(POLL) {
            shell.borrow_mut().quit = true;
        }
    }

    let mut sh = shell.borrow_mut();
    sh.save_now();
    sh.send(UiCommand::Quit);
    remove_handlers();
    Ok(())
}

/// Open the settings window and block until it is closed.
fn run_settings_window(shell: &Rc<RefCell<Shell>>, waker: &Waker) {
    shell.borrow_mut().settings_open = true;
    let app_shell = shell.clone();
    let app_waker = waker.clone();
    let result = eframe::run_native(
        "LocalVoice",
        settings::native_options(),
        Box::new(move |cc| {
            app_waker.set_egui(Some(cc.egui_ctx.clone()));
            Ok(Box::new(settings::SettingsApp::new(app_shell, cc)))
        }),
    );
    waker.set_egui(None);
    let mut sh = shell.borrow_mut();
    sh.settings_open = false;
    sh.pause_hotkey(false); // closed while recording
    sh.save_now();
    if let Err(e) = result {
        // E.g. no OpenGL 2 driver. Don't retry in a loop: show it in the menu.
        let msg = format!("Instellingenvenster kon niet openen: {e}");
        crate::logfile::line(&msg);
        sh.settings_error = Some(msg);
    }
}

/// Pump Win32 messages for up to `timeout`. Returns `false` on `WM_QUIT`.
fn idle_wait(timeout: Duration) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG,
        PM_REMOVE, QS_ALLINPUT, WM_QUIT,
    };
    // SAFETY: plain Win32 message-loop calls on the current thread with a
    // properly sized, zero-initialised MSG.
    unsafe {
        MsgWaitForMultipleObjects(None, false, timeout.as_millis() as u32, QS_ALLINPUT);
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                return false;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

fn install_handlers(waker: &Waker, commands: &Sender<UiCommand>, hotkeys: &hotkey::Hotkeys) {
    use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
    use tray_icon::menu::MenuEvent;
    use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

    let w = waker.clone();
    let cmd = commands.clone();
    let active = hotkeys.active_id.clone();
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        if e.state() == HotKeyState::Pressed && hotkey::is_active(&active, e.id()) {
            let _ = cmd.send(UiCommand::ToggleMute);
            w.send(ShellEvent::HotkeyPressed);
        }
    }));

    let w = waker.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        w.send(ShellEvent::Menu(e.id.0));
    }));

    let w = waker.clone();
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = e
        {
            w.send(ShellEvent::TrayLeftClick);
        }
    }));
}

fn remove_handlers() {
    global_hotkey::GlobalHotKeyEvent::set_event_handler(None::<fn(_)>);
    tray_icon::menu::MenuEvent::set_event_handler(None::<fn(_)>);
    tray_icon::TrayIconEvent::set_event_handler(None::<fn(_)>);
}

/// All UI state; lives on the main thread.
pub(crate) struct Shell {
    engine: Box<dyn EngineHandle>,
    commands: Sender<UiCommand>,
    pub(crate) config: Config,
    config_path: PathBuf,
    dirty_since: Option<Instant>,
    pub(crate) snapshot: UiSnapshot,
    tray: tray::Tray,
    hotkeys: hotkey::Hotkeys,
    events: Receiver<ShellEvent>,
    /// Latest engine notice (or save error) and when it arrived.
    pub(crate) notice: Option<(String, Instant)>,
    /// Neutral message ("gekopieerd", "gewijzigd door de andere pc").
    pub(crate) info: Option<(String, Instant)>,
    /// Request to open the settings window (handled by `run_ui`).
    open_settings: bool,
    settings_open: bool,
    /// Bring the already-open settings window to the front.
    pub(crate) focus_settings: bool,
    settings_error: Option<String>,
    pub(crate) quit: bool,
    last_prompt: Option<PairingPrompt>,
    /// Edit state of the settings window.
    pub(crate) form: settings::Form,
}

impl Shell {
    pub(crate) fn send(&self, cmd: UiCommand) {
        let _ = self.commands.send(cmd);
    }

    /// Change a setting: mutate the config and schedule a save.
    /// A change made by the other PC: applied exactly like a local edit, so
    /// it is saved and the window shows the new value.
    fn apply_remote(&mut self, change: crate::remote::RemoteSet) {
        use crate::remote::RemoteSet;
        match change {
            RemoteSet::Volume { value } => {
                self.edit_config(|c| c.volume = value);
                self.send(UiCommand::SetVolume(value));
            }
            RemoteSet::Sensitivity { value } => {
                self.edit_config(|c| c.sensitivity = value);
                self.send(UiCommand::SetSensitivity(value));
            }
            RemoteSet::Devices { capture, render } => {
                self.edit_config(|c| {
                    c.capture_device = capture.clone();
                    c.render_device = render.clone();
                });
                self.send(UiCommand::SetDevices { capture, render });
            }
            RemoteSet::LowLatency { on } => {
                self.edit_config(|c| c.low_latency_mode = on);
                self.send(UiCommand::SetLowLatency(on));
            }
            RemoteSet::HighPass { on } => {
                self.edit_config(|c| c.high_pass = on);
                self.send(UiCommand::SetHighPass(on));
            }
        }
        self.set_info("Instelling gewijzigd door de andere pc.");
    }

    pub(crate) fn set_info(&mut self, text: &str) {
        self.info = Some((text.into(), Instant::now()));
    }

    pub(crate) fn pause_hotkey(&self, on: bool) {
        self.hotkeys.pause(on);
    }

    pub(crate) fn edit_config(&mut self, f: impl FnOnce(&mut Config)) {
        f(&mut self.config);
        self.dirty_since.get_or_insert_with(Instant::now);
    }

    pub(crate) fn save_now(&mut self) {
        if self.dirty_since.take().is_some() {
            if let Err(e) = self.config.save(&self.config_path) {
                self.notice = Some((
                    format!("Instellingen konden niet worden opgeslagen: {e}"),
                    Instant::now(),
                ));
            }
        }
    }

    pub(crate) fn hotkey_error(&self) -> Option<&str> {
        self.hotkeys.error.as_deref()
    }

    /// Try a new mute hotkey; persists it only if registration worked.
    pub(crate) fn set_hotkey(&mut self, hk: &Hotkey) -> Result<(), String> {
        self.hotkeys.register(hk)?;
        self.hotkeys.error = None;
        let text = hk.to_string();
        self.edit_config(|c| c.hotkey = text);
        self.save_now();
        Ok(())
    }

    pub(crate) fn request_open_settings(&mut self) {
        if self.settings_open {
            self.focus_settings = true;
        } else {
            self.open_settings = true;
        }
    }

    pub(crate) fn start_pairing(&mut self) {
        self.send(UiCommand::StartPairing);
        self.request_open_settings();
    }

    pub(crate) fn forget_pairing(&mut self) {
        self.edit_config(|c| c.paired_peer = None);
        self.save_now();
        self.send(UiCommand::ForgetPairing);
    }

    pub(crate) fn set_autostart(&mut self, on: bool) {
        self.edit_config(|c| c.start_with_windows = on);
        self.save_now();
        self.send(UiCommand::SetAutostart(on));
    }

    /// Process callbacks and engine updates, refresh the tray, flush saves.
    /// Called by the idle loop and by the settings window's `logic`.
    pub(crate) fn pump(&mut self) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                ShellEvent::Menu(id) => self.on_menu(&id),
                ShellEvent::TrayLeftClick => self.request_open_settings(),
                ShellEvent::HotkeyPressed => {} // already sent; just refresh
            }
        }
        while let Some(ev) = self.engine.poll_event() {
            match ev {
                EngineEvent::Paired(peer) => {
                    self.edit_config(|c| c.paired_peer = Some(peer));
                    self.save_now();
                }
                EngineEvent::Notice(text) => self.notice = Some((text, Instant::now())),
                EngineEvent::RemoteSet(change) => self.apply_remote(change),
                EngineEvent::PeerName(name) => {
                    let known = self.config.paired_peer.as_ref().map(|p| &p.display_name);
                    if known.is_some_and(|k| *k != name) {
                        self.edit_config(|c| {
                            if let Some(p) = &mut c.paired_peer {
                                p.display_name = name;
                            }
                        });
                    }
                }
                EngineEvent::ShowWindow => self.request_open_settings(),
            }
        }
        self.snapshot = self.engine.snapshot();

        // A new pairing code pops up the window, wherever the user is.
        let prompt = self.snapshot.pairing_prompt().cloned();
        if prompt.is_some() && prompt != self.last_prompt {
            self.request_open_settings();
        }
        self.last_prompt = prompt;

        if self
            .notice
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed() > NOTICE_TIME)
        {
            self.notice = None;
        }
        if self
            .info
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed() > INFO_TIME)
        {
            self.info = None;
        }
        if self
            .dirty_since
            .is_some_and(|t| t.elapsed() >= SAVE_DEBOUNCE)
        {
            self.save_now();
        }
        let view = self.tray_view();
        self.tray.update(&view);
    }

    fn on_menu(&mut self, id: &str) {
        match id {
            tray::ID_MUTE => self.send(UiCommand::ToggleMute),
            tray::ID_SETTINGS => self.request_open_settings(),
            tray::ID_PAIR => self.start_pairing(),
            tray::ID_AUTOSTART => {
                let on = !self.config.start_with_windows;
                self.set_autostart(on);
            }
            tray::ID_FIREWALL => self.send(UiCommand::AddFirewallRule),
            tray::ID_HOTKEY_ERROR => self.request_open_settings(),
            tray::ID_QUIT => self.quit = true,
            _ => {}
        }
    }

    fn tray_view(&self) -> tray::TrayView {
        let paired = self.config.paired_peer.is_some();
        let status = &self.snapshot.status;
        let mut warnings = Vec::new();
        if let Some(e) = &self.settings_error {
            warnings.push(e.clone());
        }
        if let Some((n, _)) = &self.notice {
            warnings.push(n.clone());
        }
        if let Some(why) = self
            .snapshot
            .remote
            .as_ref()
            .and_then(|r| r.silence_reason())
        {
            warnings.push(why.into());
        }
        if self.snapshot.measuring_here {
            warnings.push(ui_model::MEASURING_HERE.into());
        }
        if self.snapshot.helping {
            warnings.push(ui_model::HELPING.into());
        }
        let pairing = match &self.snapshot.pairing {
            PairingState::Waiting { seconds_left } => {
                Some(format!("Koppelen… nog {seconds_left} s"))
            }
            PairingState::Confirm(p) => Some(format!("Bevestig code {}", p.code_text())),
            _ => None,
        };
        tray::TrayView {
            colour: ui_model::tray_colour(status),
            tooltip: ui_model::tooltip(status, paired),
            status: ui_model::status_line(status, paired),
            mute_text: ui_model::mute_menu_text(&self.config.hotkey),
            muted: self.snapshot.muted,
            autostart: self.config.start_with_windows,
            hotkey_error: self.hotkeys.error.as_ref().map(|e| {
                ui_model::truncate_utf16(&format!("⚠ {e} — kies een andere in Instellingen…"), 120)
            }),
            firewall: self.snapshot.firewall_suspected,
            warnings,
            pairing,
        }
    }
}
