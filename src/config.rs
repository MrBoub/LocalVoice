//! User settings, stored as `config.toml` in `%APPDATA%\LocalVoice\`.
//!
//! Portable (no Windows APIs), so it is unit-tested on every platform.
//!
//! Robustness rules (spec "Configuratie & opslag"):
//! - Loading never panics and never fails: a missing file gives the
//!   defaults; a file that cannot be parsed is copied to `config.toml.bak`
//!   (so the user's settings are not silently lost) and the defaults are
//!   used. Individual out-of-range values are clamped, an invalid hotkey or
//!   peer key falls back to "default" / "not paired".
//! - Saving is atomic: the new contents are written to a temporary file in
//!   the same directory, flushed to disk, and then renamed over the old file.
//!   A crash or power loss mid-save leaves either the old or the new file,
//!   never a half-written one.
//!
//! The private identity key is NOT stored here (that is `identity.key`,
//! DPAPI-protected); only the partner's public key and display name.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// File name of the settings file inside [`default_dir`].
pub const CONFIG_FILE: &str = "config.toml";
/// Directory name under `%APPDATA%`.
pub const APP_DIR: &str = "LocalVoice";
/// Default mute hotkey.
pub const DEFAULT_HOTKEY: &str = "Ctrl+Alt+M";
/// Volume range: 0 = silent, 1 = unchanged, 2 = +6 dB.
pub const VOLUME_MAX: f32 = 2.0;
/// Sensitivity range is -1..=1; the gate maps this to ±12 dB on its margin.
pub const SENSITIVITY_DB_SPAN: f32 = 12.0;

/// The paired partner PC (spec "Beveiliging": only its public key and name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedPeer {
    /// X25519 static public key, 64 lowercase hex characters.
    pub public_key_hex: String,
    /// Name shown in the tray ("Verbonden met PC-NAAM").
    pub display_name: String,
}

impl PairedPeer {
    /// Decoded public key, or `None` if `public_key_hex` is not 32 bytes of hex.
    pub fn public_key(&self) -> Option<[u8; 32]> {
        decode_hex32(&self.public_key_hex)
    }
}

/// All user settings. Every field has a default, so older or partial files
/// load fine and unknown keys (from newer versions) are ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Playback volume of the partner, 0.0..=2.0 (linear gain).
    pub volume: f32,
    /// Correction on the automatic gate threshold, -1.0..=1.0.
    /// Positive = more sensitive (gate opens sooner), maps to
    /// `sensitivity * SENSITIVITY_DB_SPAN` dB.
    pub sensitivity: f32,
    /// WASAPI endpoint id of the microphone; `None` = Windows default.
    pub capture_device: Option<String>,
    /// WASAPI endpoint id of the headset; `None` = Windows default.
    pub render_device: Option<String>,
    /// Exclusive-mode ("Lage-latency modus").
    pub low_latency_mode: bool,
    /// Mute hotkey in canonical form, e.g. "Ctrl+Alt+M". See [`Hotkey`].
    pub hotkey: String,
    /// Mirror of the `HKCU\...\Run` entry.
    pub start_with_windows: bool,
    /// The paired partner, if any.
    pub paired_peer: Option<PairedPeer>,
    /// "Andere pc mag mijn instellingen wijzigen" (remote settings, M9).
    pub allow_remote_control: bool,
    /// Experiment toggles (`[experiments]`), all off by default.
    pub experiments: crate::experiments::Experiments,
    /// "Bromfilter": high-pass the microphone at ~90 Hz (on by default;
    /// files from older versions get it too).
    pub high_pass: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            volume: 1.0,
            sensitivity: 0.0,
            capture_device: None,
            render_device: None,
            low_latency_mode: false,
            hotkey: DEFAULT_HOTKEY.to_string(),
            start_with_windows: false,
            paired_peer: None,
            allow_remote_control: true,
            experiments: Default::default(),
            high_pass: true,
        }
    }
}

/// What [`load_with_report`] found, for logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadOutcome {
    /// File parsed; `fixes` lists values that were clamped or reset.
    Loaded { fixes: Vec<String> },
    /// No file yet (first start): defaults.
    Missing,
    /// File could not be read or parsed: defaults. `backup` is where the
    /// broken file was copied to (if that worked).
    Corrupt {
        error: String,
        backup: Option<PathBuf>,
    },
}

impl Config {
    /// The parsed mute hotkey (always valid after [`Config::sanitize`]).
    pub fn hotkey(&self) -> Hotkey {
        self.hotkey.parse().unwrap_or_default()
    }

    /// Sensitivity as a dB offset on the gate margin.
    pub fn sensitivity_db(&self) -> f32 {
        self.sensitivity * SENSITIVITY_DB_SPAN
    }

    /// Clamp every value into its valid range. Returns a description of each
    /// change (empty if the config was already valid).
    pub fn sanitize(&mut self) -> Vec<String> {
        let mut fixes = Vec::new();
        let d = Config::default();

        let v = sanitize_f32(self.volume, 0.0, VOLUME_MAX, d.volume);
        if v != self.volume {
            fixes.push(format!("volume {} -> {v}", self.volume));
            self.volume = v;
        }
        let s = sanitize_f32(self.sensitivity, -1.0, 1.0, d.sensitivity);
        if s != self.sensitivity {
            fixes.push(format!("sensitivity {} -> {s}", self.sensitivity));
            self.sensitivity = s;
        }
        for (name, dev) in [
            ("capture_device", &mut self.capture_device),
            ("render_device", &mut self.render_device),
        ] {
            if dev.as_deref().is_some_and(|id| id.trim().is_empty()) {
                fixes.push(format!("{name} empty -> Windows-standaard"));
                *dev = None;
            }
        }
        match self.hotkey.parse::<Hotkey>() {
            Ok(hk) => {
                let canonical = hk.to_string();
                if canonical != self.hotkey {
                    // Only a spelling normalisation, not worth reporting.
                    self.hotkey = canonical;
                }
            }
            Err(e) => {
                fixes.push(format!(
                    "hotkey {:?} ongeldig ({e}) -> {DEFAULT_HOTKEY}",
                    self.hotkey
                ));
                self.hotkey = DEFAULT_HOTKEY.to_string();
            }
        }
        if let Some(peer) = &mut self.paired_peer {
            match peer.public_key() {
                Some(_) => peer.public_key_hex = peer.public_key_hex.to_ascii_lowercase(),
                None => {
                    fixes.push("paired_peer heeft een ongeldige sleutel -> niet gekoppeld".into());
                    self.paired_peer = None;
                }
            }
        }
        fixes
    }

    /// Serialise to TOML text.
    pub fn to_toml(&self) -> String {
        // Serialising plain data cannot fail; fall back to "" just in case.
        toml::to_string(self).unwrap_or_default()
    }

    /// Parse TOML text and sanitize it. Errors only on syntax / type errors.
    pub fn from_toml(text: &str) -> Result<(Config, Vec<String>), String> {
        let mut cfg: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        let fixes = cfg.sanitize();
        Ok((cfg, fixes))
    }

    /// Atomically write this config to `path` (creating the directory).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut cfg = self.clone();
        cfg.sanitize();
        write_atomic(path, cfg.to_toml().as_bytes())
    }
}

/// Load the config; never fails. See the module docs.
pub fn load(path: &Path) -> Config {
    load_with_report(path).0
}

/// Like [`load`], but also says what happened (for the log).
pub fn load_with_report(path: &Path) -> (Config, LoadOutcome) {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (Config::default(), LoadOutcome::Missing)
        }
        Err(e) => {
            // Unreadable (permissions, locked...): don't touch it, just use defaults.
            return (
                Config::default(),
                LoadOutcome::Corrupt {
                    error: e.to_string(),
                    backup: None,
                },
            );
        }
    };
    let parsed = std::str::from_utf8(&bytes)
        .map_err(|e| e.to_string())
        .and_then(Config::from_toml);
    match parsed {
        Ok((cfg, fixes)) => (cfg, LoadOutcome::Loaded { fixes }),
        Err(error) => {
            let backup = backup_path(path);
            let backup = fs::copy(path, &backup).ok().map(|_| backup);
            (Config::default(), LoadOutcome::Corrupt { error, backup })
        }
    }
}

/// `config.toml` -> `config.toml.bak`.
pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

/// Settings directory: `%APPDATA%\LocalVoice` on Windows; elsewhere
/// `$XDG_CONFIG_HOME/LocalVoice`, `$HOME/.config/LocalVoice`, or `./LocalVoice`.
pub fn default_dir() -> PathBuf {
    dir_from_env(|k| std::env::var_os(k))
}

/// Full path of `config.toml` in [`default_dir`].
pub fn default_path() -> PathBuf {
    default_dir().join(CONFIG_FILE)
}

fn dir_from_env(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    let non_empty = |k: &str| var(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        non_empty("APPDATA")
    } else {
        non_empty("XDG_CONFIG_HOME").or_else(|| non_empty("HOME").map(|h| h.join(".config")))
    };
    base.unwrap_or_else(|| PathBuf::from(".")).join(APP_DIR)
}

/// Write `bytes` to a temp file next to `path`, fsync, then rename over
/// `path`. `std::fs::rename` replaces an existing file on Windows too
/// (`MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`).
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let result = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn sanitize_f32(v: f32, lo: f32, hi: f32, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        default
    }
}

fn decode_hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let nib = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = nib(s[2 * i])? << 4 | nib(s[2 * i + 1])?;
    }
    Some(out)
}

/// Lowercase hex encoding of a 32-byte key (for [`PairedPeer::public_key_hex`]).
pub fn encode_hex32(key: &[u8; 32]) -> String {
    key.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// Hotkey
// ---------------------------------------------------------------------------

/// A key that can be the main key of the mute hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyKey {
    /// 'A'..='Z'
    Letter(char),
    /// '0'..='9' (top row)
    Digit(char),
    /// F1..=F24
    F(u8),
    Space,
    Pause,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    ScrollLock,
    /// Numpad 0..=9
    Numpad(u8),
}

/// Modifier set + one main key, e.g. `Ctrl+Alt+M`.
///
/// Parsing is case-insensitive, accepts `+` with optional spaces and the
/// aliases `Control`, `Option`, `Super`, `Windows` and `Meta`. Display gives
/// the canonical order `Ctrl+Alt+Shift+Win+Key`. Esc/Tab/Enter are not
/// allowed as main key.
///
/// Validation: letters, digits, space and the navigation keys need at least
/// one of Ctrl/Alt/Win (Shift alone would swallow capital letters while
/// typing in games and chat). F-keys, Pause, ScrollLock and Numpad keys may
/// stand alone or with any modifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub key: HotkeyKey,
}

impl Default for Hotkey {
    fn default() -> Self {
        Hotkey {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            key: HotkeyKey::Letter('M'),
        }
    }
}

/// Why a hotkey string was rejected. `Display` is Dutch (shown in the UI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyError {
    Empty,
    UnknownKey(String),
    NoKey,
    MultipleKeys,
    DuplicateModifier(String),
    NeedsModifier(String),
}

impl fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HotkeyError::Empty => write!(f, "Vul een sneltoets in, bijv. Ctrl+Alt+M"),
            HotkeyError::UnknownKey(k) => write!(f, "Onbekende toets \"{k}\""),
            HotkeyError::NoKey => write!(f, "Er ontbreekt een toets na de Ctrl/Alt/Shift/Win"),
            HotkeyError::MultipleKeys => write!(f, "Gebruik maar één gewone toets"),
            HotkeyError::DuplicateModifier(m) => write!(f, "{m} staat er twee keer in"),
            HotkeyError::NeedsModifier(k) => {
                write!(
                    f,
                    "{k} heeft Ctrl, Alt of Win nodig (anders kun je niet meer typen)"
                )
            }
        }
    }
}

impl std::error::Error for HotkeyError {}

impl HotkeyKey {
    fn parse(token: &str) -> Option<HotkeyKey> {
        let t = token.to_ascii_lowercase();
        let mut chars = t.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            return match c {
                'a'..='z' => Some(HotkeyKey::Letter(c.to_ascii_uppercase())),
                '0'..='9' => Some(HotkeyKey::Digit(c)),
                _ => None,
            };
        }
        if let Some(n) = t.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
            return (1..=24).contains(&n).then_some(HotkeyKey::F(n));
        }
        for prefix in ["numpad", "num"] {
            if let Some(n) = t.strip_prefix(prefix).and_then(|n| n.parse::<u8>().ok()) {
                return (n <= 9).then_some(HotkeyKey::Numpad(n));
            }
        }
        Some(match t.as_str() {
            "space" | "spatie" => HotkeyKey::Space,
            "pause" | "break" => HotkeyKey::Pause,
            "insert" | "ins" => HotkeyKey::Insert,
            "delete" | "del" => HotkeyKey::Delete,
            "home" => HotkeyKey::Home,
            "end" => HotkeyKey::End,
            "pageup" | "pgup" => HotkeyKey::PageUp,
            "pagedown" | "pgdn" => HotkeyKey::PageDown,
            "scrolllock" => HotkeyKey::ScrollLock,
            _ => return None,
        })
    }

    /// The key with this Windows virtual-key code, if it can be a hotkey.
    pub fn from_vk(vk: u16) -> Option<HotkeyKey> {
        Some(match vk {
            0x41..=0x5A => HotkeyKey::Letter(vk as u8 as char),
            0x30..=0x39 => HotkeyKey::Digit(vk as u8 as char),
            0x70..=0x87 => HotkeyKey::F((vk - 0x70 + 1) as u8),
            0x60..=0x69 => HotkeyKey::Numpad((vk - 0x60) as u8),
            0x20 => HotkeyKey::Space,
            0x13 => HotkeyKey::Pause,
            0x2D => HotkeyKey::Insert,
            0x2E => HotkeyKey::Delete,
            0x24 => HotkeyKey::Home,
            0x23 => HotkeyKey::End,
            0x21 => HotkeyKey::PageUp,
            0x22 => HotkeyKey::PageDown,
            0x91 => HotkeyKey::ScrollLock,
            _ => return None,
        })
    }

    /// W3C `KeyboardEvent.code` name ("KeyM", "Digit5", "F9", "Numpad7",
    /// "PageDown"...), as used by the `keyboard-types` / `global-hotkey` crates.
    pub fn w3c_code(self) -> String {
        match self {
            HotkeyKey::Letter(c) => format!("Key{c}"),
            HotkeyKey::Digit(c) => format!("Digit{c}"),
            other => other.to_string(),
        }
    }

    /// Keys that would block normal typing / navigation if grabbed globally
    /// without Ctrl/Alt/Win.
    fn needs_modifier(self) -> bool {
        !matches!(
            self,
            HotkeyKey::F(_) | HotkeyKey::Pause | HotkeyKey::ScrollLock | HotkeyKey::Numpad(_)
        )
    }
}

impl fmt::Display for HotkeyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HotkeyKey::Letter(c) | HotkeyKey::Digit(c) => write!(f, "{c}"),
            HotkeyKey::F(n) => write!(f, "F{n}"),
            HotkeyKey::Numpad(n) => write!(f, "Numpad{n}"),
            HotkeyKey::Space => f.write_str("Space"),
            HotkeyKey::Pause => f.write_str("Pause"),
            HotkeyKey::Insert => f.write_str("Insert"),
            HotkeyKey::Delete => f.write_str("Delete"),
            HotkeyKey::Home => f.write_str("Home"),
            HotkeyKey::End => f.write_str("End"),
            HotkeyKey::PageUp => f.write_str("PageUp"),
            HotkeyKey::PageDown => f.write_str("PageDown"),
            HotkeyKey::ScrollLock => f.write_str("ScrollLock"),
        }
    }
}

/// Result of one [`HotkeyRecorder::step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// Nothing (complete) pressed yet.
    Waiting,
    /// Esc.
    Cancelled,
    /// Pressed and released: this combination, or why it cannot be used.
    Done(Result<Hotkey, HotkeyError>),
}

/// "Druk op de toetsen": finds out which combination is pressed. It is only
/// reported once the main key is released; registering it while it is held
/// would let the key repeat toggle the mute right away.
#[derive(Debug, Clone, Default)]
pub struct HotkeyRecorder {
    /// All keys have been up since recording began (it may have been started
    /// with the space bar).
    armed: bool,
    pressed: Option<(u16, Hotkey)>,
}

impl HotkeyRecorder {
    /// Call often (every frame). `down` tells whether a virtual key is down.
    pub fn step(&mut self, down: impl Fn(u16) -> bool) -> Recorded {
        const ESC: u16 = 0x1B;
        if down(ESC) {
            return Recorded::Cancelled;
        }
        if let Some((vk, hk)) = self.pressed {
            if down(vk) {
                return Recorded::Waiting;
            }
            self.pressed = None;
            // The parser holds the rules (which keys need Ctrl/Alt/Win).
            return Recorded::Done(hk.to_string().parse());
        }
        let key = (0x08..=0x91)
            .filter(|&vk| down(vk))
            .find_map(|vk| HotkeyKey::from_vk(vk).map(|k| (vk, k)));
        match key {
            None => self.armed = true,
            Some((vk, key)) if self.armed => {
                let hk = Hotkey {
                    ctrl: down(0x11),
                    alt: down(0x12),
                    shift: down(0x10),
                    win: down(0x5B) || down(0x5C),
                    key,
                };
                self.pressed = Some((vk, hk));
            }
            Some(_) => {}
        }
        Recorded::Waiting
    }
}

impl FromStr for Hotkey {
    type Err = HotkeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.is_empty() {
            return Err(HotkeyError::Empty);
        }
        let (mut ctrl, mut alt, mut shift, mut win) = (false, false, false, false);
        let mut key = None;
        for raw in s.split('+') {
            let token = raw.trim();
            if token.is_empty() {
                // "Ctrl++" or "Ctrl+" : missing key.
                return Err(HotkeyError::NoKey);
            }
            let flag = match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "ctl" => Some(("Ctrl", &mut ctrl)),
                "alt" | "option" => Some(("Alt", &mut alt)),
                "shift" => Some(("Shift", &mut shift)),
                "win" | "windows" | "super" | "meta" | "cmd" => Some(("Win", &mut win)),
                _ => None,
            };
            match flag {
                Some((name, f)) => {
                    if *f {
                        return Err(HotkeyError::DuplicateModifier(name.into()));
                    }
                    *f = true;
                }
                None => {
                    if key.is_some() {
                        return Err(HotkeyError::MultipleKeys);
                    }
                    key = Some(
                        HotkeyKey::parse(token)
                            .ok_or_else(|| HotkeyError::UnknownKey(token.to_string()))?,
                    );
                }
            }
        }
        let key = key.ok_or(HotkeyError::NoKey)?;
        if key.needs_modifier() && !(ctrl || alt || win) {
            return Err(HotkeyError::NeedsModifier(key.to_string()));
        }
        Ok(Hotkey {
            ctrl,
            alt,
            shift,
            win,
            key,
        })
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (on, name) in [
            (self.ctrl, "Ctrl+"),
            (self.alt, "Alt+"),
            (self.shift, "Shift+"),
            (self.win, "Win+"),
        ] {
            if on {
                f.write_str(name)?;
            }
        }
        write!(f, "{}", self.key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh, empty directory per test (no extra crates needed).
    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("localvoice-cfg-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    fn full_config() -> Config {
        Config {
            volume: 1.5,
            sensitivity: -0.25,
            capture_device: Some("{0.0.1.00000000}.{abc}".into()),
            render_device: None,
            low_latency_mode: true,
            hotkey: "Ctrl+Shift+F9".into(),
            start_with_windows: true,
            paired_peer: Some(PairedPeer {
                public_key_hex: KEY.into(),
                display_name: "SPEL-PC \"2\"".into(),
            }),
            allow_remote_control: false,
            experiments: Default::default(),
            high_pass: false,
        }
    }

    #[test]
    fn defaults() {
        let c = Config::default();
        assert_eq!(c.volume, 1.0);
        assert_eq!(c.sensitivity, 0.0);
        assert_eq!(c.hotkey, "Ctrl+Alt+M");
        assert_eq!(c.hotkey(), Hotkey::default());
        assert!(c.capture_device.is_none() && c.render_device.is_none());
        assert!(!c.low_latency_mode && !c.start_with_windows);
        assert!(c.paired_peer.is_none());
        assert!(Config::default().sanitize().is_empty());
    }

    #[test]
    fn toml_round_trip() {
        let c = full_config();
        let text = c.to_toml();
        let (back, fixes) = Config::from_toml(&text).unwrap();
        assert_eq!(back, c);
        assert!(fixes.is_empty(), "{fixes:?}");
        // Default config round-trips too (None fields are omitted).
        let (d, _) = Config::from_toml(&Config::default().to_toml()).unwrap();
        assert_eq!(d, Config::default());
    }

    #[test]
    fn empty_and_partial_files_use_defaults() {
        let (c, fixes) = Config::from_toml("").unwrap();
        assert_eq!(c, Config::default());
        assert!(fixes.is_empty());
        let (c, _) = Config::from_toml("volume = 0.5\nunknown_future_key = 3\n").unwrap();
        assert_eq!(c.volume, 0.5);
        assert_eq!(c.hotkey, DEFAULT_HOTKEY);
        // A file from before the "Bromfilter" setting gets it switched on.
        assert!(c.high_pass);
        let (c, _) = Config::from_toml("high_pass = false\n").unwrap();
        assert!(!c.high_pass);
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        let (c, fixes) = Config::from_toml(
            "volume = 7.0\nsensitivity = -3\nhotkey = \"M\"\ncapture_device = \" \"",
        )
        .unwrap();
        assert_eq!(c.volume, VOLUME_MAX);
        assert_eq!(c.sensitivity, -1.0);
        assert_eq!(c.hotkey, DEFAULT_HOTKEY);
        assert_eq!(c.capture_device, None);
        assert_eq!(fixes.len(), 4, "{fixes:?}");
        let (c, _) = Config::from_toml("volume = -1.0\nsensitivity = 0.5").unwrap();
        assert_eq!(c.volume, 0.0);
        assert_eq!(c.sensitivity_db(), 6.0);
    }

    #[test]
    fn non_finite_values_reset_to_default() {
        let (c, fixes) = Config::from_toml("volume = nan\nsensitivity = inf").unwrap();
        assert_eq!(c.volume, 1.0);
        assert_eq!(c.sensitivity, 0.0);
        assert_eq!(fixes.len(), 2);
    }

    #[test]
    fn hotkey_spelling_is_normalised_silently() {
        let (c, fixes) = Config::from_toml("hotkey = \"alt + ctrl + m\"").unwrap();
        assert_eq!(c.hotkey, "Ctrl+Alt+M");
        assert!(fixes.is_empty());
    }

    #[test]
    fn invalid_peer_key_unpairs() {
        let text = "[paired_peer]\npublic_key_hex = \"xyz\"\ndisplay_name = \"A\"\n";
        let (c, fixes) = Config::from_toml(text).unwrap();
        assert!(c.paired_peer.is_none());
        assert_eq!(fixes.len(), 1);
        let upper = format!(
            "[paired_peer]\npublic_key_hex = \"{}\"\ndisplay_name = \"A\"\n",
            KEY.to_uppercase()
        );
        let (c, _) = Config::from_toml(&upper).unwrap();
        assert_eq!(c.paired_peer.unwrap().public_key_hex, KEY);
    }

    #[test]
    fn hex_helpers() {
        let peer = full_config().paired_peer.unwrap();
        let key = peer.public_key().unwrap();
        assert_eq!(key[0], 0x00);
        assert_eq!(key[1], 0x11);
        assert_eq!(key[31], 0xff);
        assert_eq!(encode_hex32(&key), KEY);
        assert!(decode_hex32(&KEY[..62]).is_none());
        assert!(decode_hex32(&format!("{}g", &KEY[..63])).is_none());
        // Multi-byte UTF-8 of the right byte length must not panic.
        assert!(decode_hex32(&"é".repeat(32)).is_none());
    }

    #[test]
    fn type_errors_are_parse_errors() {
        assert!(Config::from_toml("volume = \"luid\"").is_err());
        assert!(Config::from_toml("this is not toml").is_err());
        assert!(Config::from_toml("[paired_peer]\ndisplay_name = \"A\"").is_err());
    }

    #[test]
    fn load_missing_file_gives_defaults() {
        let dir = temp_dir("missing");
        let (c, outcome) = load_with_report(&dir.join(CONFIG_FILE));
        assert_eq!(c, Config::default());
        assert_eq!(outcome, LoadOutcome::Missing);
        assert!(
            !dir.join(CONFIG_FILE).exists(),
            "load must not create files"
        );
    }

    #[test]
    fn save_then_load() {
        let dir = temp_dir("save").join("nested").join("LocalVoice");
        let path = dir.join(CONFIG_FILE);
        let c = full_config();
        c.save(&path).unwrap();
        let (back, outcome) = load_with_report(&path);
        assert_eq!(back, c);
        assert_eq!(outcome, LoadOutcome::Loaded { fixes: vec![] });
        // Overwrite an existing file.
        let mut c2 = c.clone();
        c2.volume = 0.25;
        c2.paired_peer = None;
        c2.save(&path).unwrap();
        assert_eq!(load(&path), c2);
        // No temp files left behind.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(CONFIG_FILE)]);
    }

    #[test]
    fn save_sanitizes() {
        let dir = temp_dir("sanitize");
        let path = dir.join(CONFIG_FILE);
        let c = Config {
            volume: 9.0,
            hotkey: "nonsense".into(),
            ..Config::default()
        };
        c.save(&path).unwrap();
        let back = load(&path);
        assert_eq!(back.volume, VOLUME_MAX);
        assert_eq!(back.hotkey, DEFAULT_HOTKEY);
    }

    #[test]
    fn corrupt_file_is_backed_up() {
        let dir = temp_dir("corrupt");
        let path = dir.join(CONFIG_FILE);
        let garbage = b"volume = = 3\n\xff\xfe";
        fs::write(&path, garbage).unwrap();
        let (c, outcome) = load_with_report(&path);
        assert_eq!(c, Config::default());
        let LoadOutcome::Corrupt { backup, .. } = outcome else {
            panic!("expected Corrupt, got {outcome:?}");
        };
        let backup = backup.unwrap();
        assert_eq!(backup, dir.join("config.toml.bak"));
        assert_eq!(fs::read(&backup).unwrap(), garbage);
        // Saving afterwards replaces the corrupt file but keeps the backup.
        Config::default().save(&path).unwrap();
        assert_eq!(load(&path), Config::default());
        assert!(backup.exists());
    }

    #[test]
    fn invalid_utf8_is_corrupt() {
        let dir = temp_dir("utf8");
        let path = dir.join(CONFIG_FILE);
        fs::write(&path, [0xffu8, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            load_with_report(&path).1,
            LoadOutcome::Corrupt { .. }
        ));
    }

    #[test]
    fn unreadable_path_does_not_panic() {
        // A directory where the file should be: read fails, not NotFound.
        let dir = temp_dir("isdir");
        let path = dir.join(CONFIG_FILE);
        fs::create_dir_all(&path).unwrap();
        let (c, outcome) = load_with_report(&path);
        assert_eq!(c, Config::default());
        assert!(matches!(outcome, LoadOutcome::Corrupt { backup: None, .. }));
        // And saving onto a directory fails cleanly, leaving no temp file.
        assert!(Config::default().save(&path).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn backup_path_appends_suffix() {
        assert_eq!(
            backup_path(Path::new("a/b/config.toml")),
            Path::new("a/b/config.toml.bak")
        );
    }

    #[test]
    fn default_dir_from_env() {
        use std::ffi::OsString;
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| OsString::from(*v))
            }
        };
        if cfg!(windows) {
            assert_eq!(
                dir_from_env(env(&[("APPDATA", r"C:\Users\x\AppData\Roaming")])),
                PathBuf::from(r"C:\Users\x\AppData\Roaming").join("LocalVoice")
            );
        } else {
            assert_eq!(
                dir_from_env(env(&[("XDG_CONFIG_HOME", "/x/cfg"), ("HOME", "/home/u")])),
                PathBuf::from("/x/cfg/LocalVoice")
            );
            assert_eq!(
                dir_from_env(env(&[("XDG_CONFIG_HOME", ""), ("HOME", "/home/u")])),
                PathBuf::from("/home/u/.config/LocalVoice")
            );
        }
        assert_eq!(dir_from_env(env(&[])), PathBuf::from("./LocalVoice"));
        assert!(default_path().ends_with("LocalVoice/config.toml") || cfg!(windows));
    }

    #[test]
    fn hotkey_parse_valid() {
        let cases = [
            ("Ctrl+Alt+M", "Ctrl+Alt+M"),
            ("ctrl+alt+m", "Ctrl+Alt+M"),
            (" Alt + Ctrl + m ", "Ctrl+Alt+M"),
            ("Control+Shift+5", "Ctrl+Shift+5"),
            ("Win+Space", "Win+Space"),
            ("F9", "F9"),
            ("shift+f24", "Shift+F24"),
            ("Pause", "Pause"),
            ("Num7", "Numpad7"),
            ("ScrollLock", "ScrollLock"),
            ("ctrl+pgdn", "Ctrl+PageDown"),
            ("Super+Alt+Shift+Ctrl+Z", "Ctrl+Alt+Shift+Win+Z"),
        ];
        for (input, canonical) in cases {
            let hk: Hotkey = input.parse().unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(hk.to_string(), canonical, "{input}");
            // Canonical form re-parses to the same value.
            assert_eq!(canonical.parse::<Hotkey>().unwrap(), hk);
        }
        let hk: Hotkey = "Ctrl+Alt+M".parse().unwrap();
        assert!(hk.ctrl && hk.alt && !hk.shift && !hk.win);
        assert_eq!(hk.key, HotkeyKey::Letter('M'));
    }

    #[test]
    fn hotkey_w3c_codes() {
        let code = |s: &str| s.parse::<Hotkey>().unwrap().key.w3c_code();
        assert_eq!(code("Ctrl+Alt+M"), "KeyM");
        assert_eq!(code("Ctrl+7"), "Digit7");
        assert_eq!(code("F12"), "F12");
        assert_eq!(code("Num3"), "Numpad3");
        assert_eq!(code("Ctrl+PgUp"), "PageUp");
        assert_eq!(code("Ctrl+Space"), "Space");
        assert_eq!(code("ScrollLock"), "ScrollLock");
    }

    #[test]
    fn hotkey_parse_invalid() {
        use HotkeyError::*;
        let cases: [(&str, HotkeyError); 11] = [
            ("", Empty),
            ("   ", Empty),
            ("Ctrl+Alt", NoKey),
            ("Ctrl+", NoKey),
            ("Ctrl++M", NoKey),
            ("Ctrl+M+K", MultipleKeys),
            ("Ctrl+Ctrl+M", DuplicateModifier("Ctrl".into())),
            ("Ctrl+Esc", UnknownKey("Esc".into())),
            ("Ctrl+F25", UnknownKey("F25".into())),
            ("M", NeedsModifier("M".into())),
            ("Shift+Space", NeedsModifier("Space".into())),
        ];
        for (input, err) in cases {
            assert_eq!(input.parse::<Hotkey>(), Err(err), "{input:?}");
        }
        // Errors render as Dutch text without panicking.
        assert!(NeedsModifier("M".into()).to_string().contains("Ctrl"));
        assert!("Ctrl+é".parse::<Hotkey>().is_err());
    }

    #[test]
    fn every_hotkey_key_has_its_virtual_key() {
        let keys: Vec<HotkeyKey> = (0..256).filter_map(HotkeyKey::from_vk).collect();
        // 26 letters, 10 digits, 24 F-keys, 10 numpad, 9 others.
        assert_eq!(keys.len(), 79);
        for k in keys {
            assert_eq!(HotkeyKey::parse(&k.to_string()), Some(k));
        }
    }

    #[test]
    fn recording_a_hotkey() {
        let mut r = HotkeyRecorder::default();
        let mut step = |keys: &[u16]| r.step(|vk| keys.contains(&vk));
        let (ctrl, alt, m) = (0x11, 0x12, 0x4D);
        // Started with the space bar: that one does not count.
        assert_eq!(step(&[0x20]), Recorded::Waiting);
        assert_eq!(step(&[]), Recorded::Waiting);
        assert_eq!(step(&[ctrl]), Recorded::Waiting);
        assert_eq!(step(&[ctrl, alt, m]), Recorded::Waiting);
        // Modifiers released first is fine; done when M goes up.
        assert_eq!(step(&[m]), Recorded::Waiting);
        assert_eq!(step(&[]), Recorded::Done(Ok(Hotkey::default())));
        // Numpad and Pause on their own; a letter needs a modifier.
        assert_eq!(step(&[0x67]), Recorded::Waiting);
        assert_eq!(step(&[]), Recorded::Done("Numpad7".parse()));
        assert_eq!(step(&[0x13]), Recorded::Waiting);
        assert_eq!(step(&[]), Recorded::Done("Pause".parse()));
        assert_eq!(step(&[m]), Recorded::Waiting);
        assert_eq!(
            step(&[]),
            Recorded::Done(Err(HotkeyError::NeedsModifier("M".into())))
        );
        assert_eq!(step(&[ctrl, 0x1B]), Recorded::Cancelled);
    }
}
