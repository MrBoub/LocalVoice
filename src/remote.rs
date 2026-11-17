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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RemoteMsg {
    State { state: RemoteState },
    Devices { devices: RemoteDevices },
    Set { change: RemoteSet },
    RequestDevices,
}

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
    }

    #[test]
    fn state_message_is_small() {
        let m = RemoteMsg::State {
            state: RemoteState::default(),
        };
        assert!(encode(&m).unwrap().len() < 600);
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
