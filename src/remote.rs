//! Remote settings (M9, issue #10): one PC views and changes the other's
//! LocalVoice settings over the existing encrypted session.
//!
//! Messages travel as engine control messages (see `Engine::send_control`),
//! serialised as small TOML documents. Every PC:
//! * sends [`RemoteMsg::State`] about once per second while connected
//!   (settings + live statistics, a few hundred bytes);
//! * sends [`RemoteMsg::Devices`] on connect, on request and when its device
//!   list changes;
//! * applies a [`RemoteMsg::Set`] only if its own "Andere pc mag mijn
//!   instellingen wijzigen" box is ticked, through the same path as a local
//!   change (so it is saved in its config and shown in its window).

use serde::{Deserialize, Serialize};

use crate::protocol::{CONTROL_MAGIC, MAX_CONTROL_LEN};

/// Max body size (the engine adds the 4-byte marker).
pub const MAX_BODY: usize = MAX_CONTROL_LEN - CONTROL_MAGIC.len();
/// Device names are cut to this many characters on the wire.
const MAX_NAME: usize = 60;

/// Live numbers of the other PC (read-only on this side).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteStats {
    pub latency_ms: f32,
    pub gate_open: bool,
    pub mic_db: f32,
    pub floor_db: f32,
    pub underruns: u64,
    pub loss_percent: f32,
    pub exclusive: bool,
    pub capture_period_ms: f32,
    pub render_period_ms: f32,
    /// Gate open threshold, dBFS (absent from older versions).
    #[serde(default)]
    pub threshold_db: f32,
}

/// Fast level-meter reading, sent ~10x per second while the other PC shows
/// its "Andere pc" section (see [`RemoteMsg::WatchLevels`]). dBFS (RMS).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteLevels {
    /// Peak mic level since the previous reading.
    pub level_db: f32,
    pub threshold_db: f32,
    pub floor_db: f32,
    /// The gate was open at some moment since the previous reading.
    pub open: bool,
}

/// Settings + statistics of the other PC.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteState {
    /// Whether that PC accepts changes from this one.
    pub allow_remote: bool,
    pub volume: f32,
    pub sensitivity: f32,
    pub low_latency: bool,
    /// Chosen device ids; absent = Windows default.
    pub capture_device: Option<String>,
    pub render_device: Option<String>,
    pub stats: RemoteStats,
    /// `Experiments::summary()` of that PC (absent from older versions).
    #[serde(default)]
    pub experiments: String,
    /// That PC is being measured right now ("Meting bezig").
    #[serde(default)]
    pub measuring: bool,
    /// `localvoice::VERSION` of that PC; empty = a version without this field.
    #[serde(default)]
    pub version: String,
    /// "Bromfilter" on.
    #[serde(default)]
    pub high_pass: bool,
    /// Windows name of that PC (see [`clean_name`]); empty = older version.
    #[serde(default)]
    pub name: String,
    /// The person there muted their microphone.
    #[serde(default)]
    pub muted: bool,
    /// A sound device there does not open: they hear and send nothing.
    #[serde(default)]
    pub no_sound: bool,
    /// Names of the devices in use there (shown behind "Windows-standaard").
    #[serde(default)]
    pub mic_name: String,
    #[serde(default)]
    pub out_name: String,
}

/// Longest PC name shown.
const MAX_PC_NAME: usize = 24;
/// Longest name of a device in use.
const MAX_OPEN_NAME: usize = 40;

/// A device name for [`RemoteState::mic_name`]: short enough for the message.
pub fn open_name(name: &str) -> String {
    name.chars().take(MAX_OPEN_NAME).collect()
}

/// A PC name fit for one line in the tray: printable, trimmed, short.
pub fn clean_name(name: &str) -> String {
    let printable: String = name.chars().filter(|c| !c.is_control()).collect();
    printable.trim().chars().take(MAX_PC_NAME).collect()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteDevice {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteDevices {
    pub capture: Vec<RemoteDevice>,
    pub render: Vec<RemoteDevice>,
}

/// A change requested by the other PC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "set", rename_all = "snake_case")]
pub enum RemoteSet {
    Volume {
        value: f32,
    },
    Sensitivity {
        value: f32,
    },
    Devices {
        capture: Option<String>,
        render: Option<String>,
    },
    LowLatency {
        on: bool,
    },
    HighPass {
        on: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RemoteMsg {
    State {
        state: RemoteState,
    },
    Devices {
        devices: RemoteDevices,
    },
    Set {
        change: RemoteSet,
    },
    RequestDevices,
    /// "Rondetijd meten" (spec-nightly.md): the sender wants to measure the
    /// round trip. The receiver opens its gate for at most `duration_ms`
    /// (capped at 10 s) if its "Andere pc mag mijn instellingen wijzigen"
    /// box is ticked, and answers with [`RemoteMsg::MeasureReply`].
    MeasureStart {
        id: u32,
        duration_ms: u32,
    },
    MeasureReply {
        id: u32,
        accepted: bool,
    },
    /// Measurement over (or cancelled): close the gate again.
    MeasureStop {
        id: u32,
    },
    /// "Automatisch vergelijken" ([`crate::compare`]): please measure the
    /// round trip through *my* headset and send me the result.
    MeasureAsk {
        id: u32,
    },
    MeasureResult {
        id: u32,
        /// Median; absent = no chirp found.
        #[serde(default)]
        ms: Option<f32>,
        #[serde(default)]
        spread_ms: f32,
        #[serde(default)]
        reliable: bool,
        #[serde(default)]
        declined: bool,
    },
    /// "Send me your level meter for the next [`WATCH_LEVELS_FOR`]": the
    /// sender shows the "Andere pc" section. Repeated about every second.
    WatchLevels,
    Levels {
        levels: RemoteLevels,
    },
}

/// How long one [`RemoteMsg::WatchLevels`] keeps the levels coming.
pub const WATCH_LEVELS_FOR: std::time::Duration = std::time::Duration::from_secs(3);

/// Longest gate opening a [`RemoteMsg::MeasureStart`] can ask for.
pub const MAX_MEASURE_MS: u32 = 10_000;

fn short(name: &str) -> String {
    name.chars().take(MAX_NAME).collect()
}

impl RemoteDevices {
    /// Builds a list that is guaranteed to fit in one control message,
    /// dropping devices from the end if needed.
    pub fn fitting(
        capture: impl IntoIterator<Item = (String, String)>,
        render: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let conv = |it: &mut dyn Iterator<Item = (String, String)>| {
            it.map(|(id, name)| RemoteDevice {
                id,
                name: short(&name),
            })
            .collect::<Vec<_>>()
        };
        let mut d = RemoteDevices {
            capture: conv(&mut capture.into_iter()),
            render: conv(&mut render.into_iter()),
        };
        while encode(&RemoteMsg::Devices { devices: d.clone() }).is_none() {
            if d.capture.len() >= d.render.len() {
                d.capture.pop();
            } else {
                d.render.pop();
            }
            if d.capture.is_empty() && d.render.is_empty() {
                break;
            }
        }
        d
    }
}

/// Serialises a message; `None` if it would not fit in one control message.
pub fn encode(msg: &RemoteMsg) -> Option<Vec<u8>> {
    let text = toml::to_string(msg).ok()?;
    (text.len() <= MAX_BODY).then(|| text.into_bytes())
}

/// Parses a message from the other PC. Unknown or malformed input → `None`.
pub fn decode(body: &[u8]) -> Option<RemoteMsg> {
    if body.len() > MAX_BODY {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let mut msg: RemoteMsg = toml::from_str(text).ok()?;
    // Never trust numbers from the wire.
    if let RemoteMsg::Set { change } = &mut msg {
        match change {
            RemoteSet::Volume { value } => *value = finite(*value, 1.0).clamp(0.0, 2.0),
            RemoteSet::Sensitivity { value } => *value = finite(*value, 0.0).clamp(-1.0, 1.0),
            _ => {}
        }
    }
    if let RemoteMsg::State { state } = &mut msg {
        state.name = clean_name(&state.name);
    }
    if let RemoteMsg::MeasureStart { duration_ms, .. } = &mut msg {
        *duration_ms = (*duration_ms).min(MAX_MEASURE_MS);
    }
    if let RemoteMsg::MeasureResult { ms, spread_ms, .. } = &mut msg {
        *ms = ms.filter(|v| v.is_finite() && (0.0..2000.0).contains(v));
        *spread_ms = finite(*spread_ms, 0.0).clamp(0.0, 2000.0);
    }
    if let RemoteMsg::Levels { levels } = &mut msg {
        for v in [
            &mut levels.level_db,
            &mut levels.threshold_db,
            &mut levels.floor_db,
        ] {
            *v = finite(*v, -100.0).clamp(-100.0, 0.0);
        }
    }
    Some(msg)
}

fn finite(x: f32, default: f32) -> f32 {
    if x.is_finite() {
        x
    } else {
        default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(m: RemoteMsg) {
        let bytes = encode(&m).expect("fits");
        assert_eq!(decode(&bytes), Some(m));
    }

    #[test]
    fn all_messages_roundtrip() {
        roundtrip(RemoteMsg::State {
            state: RemoteState {
                allow_remote: true,
                volume: 1.2,
                sensitivity: -0.25,
                low_latency: true,
                capture_device: Some("{0.0.1.00000000}.{abc}".into()),
                render_device: None,
                stats: RemoteStats {
                    latency_ms: 18.5,
                    gate_open: true,
                    mic_db: -40.0,
                    ..Default::default()
                },
                experiments: "fase_jitter=aan".into(),
                measuring: true,
                version: "0.1.0+abc1234".into(),
                high_pass: true,
                name: "SPEL-PC".into(),
                muted: true,
                no_sound: true,
                mic_name: "Mic".into(),
                out_name: "Koptelefoon".into(),
            },
        });
        roundtrip(RemoteMsg::Devices {
            devices: RemoteDevices {
                capture: vec![RemoteDevice {
                    id: "a".into(),
                    name: "Mic".into(),
                }],
                render: vec![],
            },
        });
        roundtrip(RemoteMsg::Set {
            change: RemoteSet::Volume { value: 0.8 },
        });
        roundtrip(RemoteMsg::Set {
            change: RemoteSet::Devices {
                capture: None,
                render: Some("x".into()),
            },
        });
        roundtrip(RemoteMsg::Set {
            change: RemoteSet::LowLatency { on: false },
        });
        roundtrip(RemoteMsg::RequestDevices);
        roundtrip(RemoteMsg::MeasureStart {
            id: 7,
            duration_ms: 6500,
        });
        roundtrip(RemoteMsg::MeasureReply {
            id: 7,
            accepted: false,
        });
        roundtrip(RemoteMsg::MeasureStop { id: 7 });
        roundtrip(RemoteMsg::MeasureAsk { id: 8 });
        for ms in [Some(84.25), None] {
            roundtrip(RemoteMsg::MeasureResult {
                id: 8,
                ms,
                spread_ms: 0.5,
                reliable: ms.is_some(),
                declined: ms.is_none(),
            });
        }
        roundtrip(RemoteMsg::Set {
            change: RemoteSet::HighPass { on: true },
        });
        roundtrip(RemoteMsg::WatchLevels);
        roundtrip(RemoteMsg::Levels {
            levels: RemoteLevels {
                level_db: -42.5,
                threshold_db: -50.0,
                floor_db: -61.0,
                open: true,
            },
        });
    }

    #[test]
    fn measure_duration_is_capped_and_old_state_still_parses() {
        let m = decode(b"type = \"measure_start\"\nid = 1\nduration_ms = 3600000\n").unwrap();
        assert_eq!(
            m,
            RemoteMsg::MeasureStart {
                id: 1,
                duration_ms: MAX_MEASURE_MS
            }
        );
        // A state message from a build without `experiments`/`measuring`.
        let mut old = toml::to_string(&RemoteMsg::State {
            state: RemoteState::default(),
        })
        .unwrap();
        old = old
            .lines()
            .filter(|l| {
                ![
                    "experiments",
                    "measuring",
                    "version",
                    "high_pass",
                    "threshold_db",
                    "name",
                    "muted",
                    "no_sound",
                    "mic_name",
                    "out_name",
                ]
                .iter()
                .any(|k| l.starts_with(k))
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(matches!(
            decode(old.as_bytes()),
            Some(RemoteMsg::State { .. })
        ));
    }

    #[test]
    fn state_message_is_small() {
        let m = RemoteMsg::State {
            state: RemoteState::default(),
        };
        assert!(encode(&m).unwrap().len() < 600);
    }

    /// Everything filled in with the longest realistic values must still fit
    /// in one message, or the other PC would silently stop getting updates.
    #[test]
    fn full_state_message_fits() {
        let mut all_on = crate::experiments::Experiments::default();
        all_on.apply_list("all");
        let id = "{0.0.1.00000000}.{12345678-1234-1234-1234-123456789012}";
        let m = RemoteMsg::State {
            state: RemoteState {
                capture_device: Some(id.into()),
                render_device: Some(id.into()),
                experiments: all_on.summary(),
                version: "10.20.30+abcdef0".into(),
                name: "X".repeat(MAX_PC_NAME),
                mic_name: open_name(&"é".repeat(99)),
                out_name: open_name(&"é".repeat(99)),
                stats: RemoteStats {
                    latency_ms: -123.456_79,
                    mic_db: -99.987_654,
                    floor_db: -99.987_654,
                    threshold_db: -99.987_654,
                    underruns: u32::MAX as u64,
                    loss_percent: 12.345_679,
                    capture_period_ms: 2.666_666_7,
                    render_period_ms: 2.666_666_7,
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        let len = encode(&m).expect("fits").len();
        assert!(len < MAX_BODY - 100, "only {} bytes left", MAX_BODY - len);
    }

    #[test]
    fn pc_names_are_cleaned() {
        assert_eq!(clean_name("  SPEL-PC\r\n"), "SPEL-PC");
        assert_eq!(clean_name("\u{7}\t"), "");
        assert_eq!(clean_name(&"é".repeat(99)).chars().count(), MAX_PC_NAME);
    }

    #[test]
    fn huge_device_lists_are_trimmed_to_fit() {
        let many = (0..40).map(|i| (format!("{{0.0.1.00000000}}.{{{i:032}}}"), "X".repeat(200)));
        let d = RemoteDevices::fitting(many.clone(), many);
        let bytes = encode(&RemoteMsg::Devices { devices: d.clone() }).expect("fits");
        assert!(bytes.len() <= MAX_BODY);
        assert!(
            !d.capture.is_empty() && d.capture.iter().all(|x| x.name.chars().count() <= MAX_NAME)
        );
    }

    #[test]
    fn hostile_input_is_rejected_or_clamped() {
        assert_eq!(decode(b"\xff\xfe garbage"), None);
        let m = decode(
            b"type = \"levels\"\n[levels]\nlevel_db = nan\nthreshold_db = 50.0\nfloor_db = -1e9\nopen = true\n",
        )
        .unwrap();
        assert_eq!(
            m,
            RemoteMsg::Levels {
                levels: RemoteLevels {
                    level_db: -100.0,
                    threshold_db: 0.0,
                    floor_db: -100.0,
                    open: true
                }
            }
        );
        assert_eq!(decode(b"type = \"launch_missiles\""), None);
        assert_eq!(decode(&vec![b'a'; MAX_BODY + 1]), None);
        let m = decode(b"type = \"set\"\n[change]\nset = \"volume\"\nvalue = 99.0\n").unwrap();
        assert_eq!(
            m,
            RemoteMsg::Set {
                change: RemoteSet::Volume { value: 2.0 }
            }
        );
        let m = decode(b"type = \"set\"\n[change]\nset = \"sensitivity\"\nvalue = nan\n").unwrap();
        assert_eq!(
            m,
            RemoteMsg::Set {
                change: RemoteSet::Sensitivity { value: 0.0 }
            }
        );
    }
}
