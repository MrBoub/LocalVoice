//! "Rondetijd meten" protocol between the two PCs (spec-nightly.md).
//!
//! ```text
//!  PC A (Initiator)                         PC B (respond)
//!  MeasureStart{id, duration_ms} ─────────► allowed? begin_remote_measure
//!                      ◄──────────────────  MeasureReply{id, accepted}
//!  accepted: engine.measure_begin (chirps out, recording in)
//!  ... ~5 s ...
//!  measure_take + analyse
//!  MeasureStop{id} ───────────────────────► end_remote_measure
//! ```
//!
//! Portable (no Windows APIs): the tray app (`app.rs`) and the self-test
//! harness both drive it with the engine's control channel. B never relies
//! on A for safety: its engine closes the gate by itself after
//! `duration_ms` (max 10 s), on link loss and on an audio restart.

use std::time::{Duration, Instant};

use crate::engine::{Engine, MeasureCapture, MeasureStatus};
use crate::link::LinkStatus;
use crate::remote::{self, RemoteMsg};
use crate::roundtrip::{self, RoundTripResult};

/// How long A waits for B's answer.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
/// Extra gate time B grants beyond the measurement itself (reply latency,
/// render buffers). Total stays under 10 s.
const REMOTE_MARGIN_MS: u64 = 1500;

/// Dutch text shown on A when B declines.
pub const DECLINED: &str = "Andere pc staat dit niet toe";

/// Progress of a measurement started on this PC.
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    /// Waiting for the other PC to answer.
    Waiting,
    /// Chirps playing; fraction done 0..1.
    Running(f32),
    Finished(RoundTripResult),
    /// Dutch reason.
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    AwaitReply,
    Running,
    Declined,
    Over,
}

/// PC A's side of one measurement.
#[derive(Debug)]
pub struct Initiator {
    pub id: u32,
    phase: Phase,
    started: Instant,
    /// Raw data of the finished measurement (diagnostics, self-test).
    pub last_capture: Option<MeasureCapture>,
}

/// How long B's gate may stay open for one measurement.
pub fn remote_duration_ms() -> u32 {
    ((roundtrip::duration_ms() + REMOTE_MARGIN_MS) as u32).min(remote::MAX_MEASURE_MS)
}

fn send(engine: &Engine, msg: &RemoteMsg) {
    if let Some(body) = remote::encode(msg) {
        engine.send_control(body);
    }
}

impl Initiator {
    /// Asks the other PC to take part. Nothing is sent as audio until it
    /// accepts.
    pub fn start(engine: &Engine, id: u32) -> Initiator {
        send(
            engine,
            &RemoteMsg::MeasureStart {
                id,
                duration_ms: remote_duration_ms(),
            },
        );
        crate::logfile::line(format!("Rondetijdmeting #{id} gevraagd aan de andere pc"));
        Initiator {
            id,
            phase: Phase::AwaitReply,
            started: Instant::now(),
            last_capture: None,
        }
    }

    /// Feeds a message from the other PC. Returns true if it was ours.
    pub fn on_message(&mut self, engine: &Engine, msg: &RemoteMsg) -> bool {
        let RemoteMsg::MeasureReply { id, accepted } = *msg else {
            return false;
        };
        if id != self.id || self.phase != Phase::AwaitReply {
            return true;
        }
        if accepted {
            let marks = (0..roundtrip::COUNT).map(roundtrip::chirp_offset).collect();
            engine.measure_begin(roundtrip::sequence(), marks, roundtrip::record_len());
            self.phase = Phase::Running;
            self.started = Instant::now();
        } else {
            self.phase = Phase::Declined;
        }
        true
    }

    fn fail(&mut self, engine: &Engine, why: &str) -> Progress {
        if self.phase == Phase::Running {
            engine.measure_cancel();
            send(engine, &RemoteMsg::MeasureStop { id: self.id });
        }
        self.phase = Phase::Over;
        crate::logfile::line(format!("Rondetijdmeting #{} mislukt: {why}", self.id));
        Progress::Failed(why.to_string())
    }

    /// Advances the measurement; call ~10x per second. Once it returns
    /// `Finished` or `Failed` the measurement is over (B told to stop).
    pub fn poll(&mut self, engine: &Engine) -> Progress {
        if self.phase == Phase::Over {
            return Progress::Failed("Meting al afgelopen".into());
        }
        if self.phase == Phase::Declined {
            self.phase = Phase::Over;
            crate::logfile::line(format!(
                "Rondetijdmeting #{}: andere pc weigert (vinkje 'Op afstand' uit)",
                self.id
            ));
            return Progress::Failed(DECLINED.into());
        }
        if engine.state().link != LinkStatus::Connected {
            return self.fail(engine, "Verbinding verbroken");
        }
        match self.phase {
            Phase::AwaitReply => {
                if self.started.elapsed() > REPLY_TIMEOUT {
                    return self.fail(
                        engine,
                        "Geen antwoord van de andere pc (werk beide pc's bij naar dezelfde versie)",
                    );
                }
                Progress::Waiting
            }
            _ => match engine.measure_status() {
                MeasureStatus::Running(f) => {
                    let limit = Duration::from_millis(roundtrip::duration_ms() + 3000);
                    if self.started.elapsed() > limit {
                        return self.fail(engine, "Meting duurde te lang (geen audio?)");
                    }
                    Progress::Running(f)
                }
                MeasureStatus::Aborted => self.fail(engine, "Afgebroken: audio herstart"),
                MeasureStatus::Idle => self.fail(engine, "Afgebroken"),
                MeasureStatus::Finished => {
                    let cap = engine.measure_take();
                    send(engine, &RemoteMsg::MeasureStop { id: self.id });
                    self.phase = Phase::Over;
                    let Some(cap) = cap else {
                        return Progress::Failed("Afgebroken".into());
                    };
                    let r = roundtrip::analyse(&cap.recv, &cap.map, &cap.send_s);
                    crate::logfile::line(format!(
                        "Rondetijdmeting #{}: {} | {}",
                        self.id,
                        r.line(),
                        r.details()
                    ));
                    self.last_capture = Some(cap);
                    Progress::Finished(r)
                }
            },
        }
    }

    /// Stops early (window closed, app exit).
    pub fn cancel(&mut self, engine: &Engine) {
        if self.phase != Phase::Over {
            engine.measure_cancel();
            send(engine, &RemoteMsg::MeasureStop { id: self.id });
            self.phase = Phase::Over;
        }
    }
}

/// PC B's side: handles `MeasureStart` / `MeasureStop` and returns the
/// reply to send, if any. `allow_remote` is the "Andere pc mag mijn
/// instellingen wijzigen" box. Other messages are ignored (`None`).
pub fn respond(engine: &Engine, allow_remote: bool, msg: &RemoteMsg) -> Option<RemoteMsg> {
    match *msg {
        RemoteMsg::MeasureStart { id, duration_ms } => {
            let accepted = allow_remote;
            if accepted {
                let ms = duration_ms.min(remote::MAX_MEASURE_MS);
                engine.begin_remote_measure(Duration::from_millis(ms as u64));
                crate::logfile::line(format!(
                    "Rondetijdmeting #{id} door de andere pc: gate open (max {ms} ms)"
                ));
            } else {
                crate::logfile::line(format!(
                    "Rondetijdmeting #{id} door de andere pc geweigerd (niet toegestaan)"
                ));
            }
            Some(RemoteMsg::MeasureReply { id, accepted })
        }
        RemoteMsg::MeasureStop { id } => {
            if engine.remote_measure_active() {
                crate::logfile::line(format!("Rondetijdmeting #{id} klaar: gate weer normaal"));
            }
            engine.end_remote_measure();
            None
        }
        _ => None,
    }
}

/// Handles one control message on either side; sends B's reply. Returns
/// true if the message belonged to the measurement protocol.
pub fn dispatch(
    engine: &Engine,
    allow_remote: bool,
    initiator: Option<&mut Initiator>,
    msg: &RemoteMsg,
) -> bool {
    match msg {
        RemoteMsg::MeasureStart { .. } | RemoteMsg::MeasureStop { .. } => {
            if let Some(reply) = respond(engine, allow_remote, msg) {
                send(engine, &reply);
            }
            true
        }
        RemoteMsg::MeasureReply { .. } => {
            if let Some(i) = initiator {
                i.on_message(engine, msg);
            }
            true
        }
        _ => false,
    }
}

/// Why a remote settings change must be refused right now, if it must:
/// while the other PC measures, nothing may change under it (D14).
pub fn set_blocked(engine: &Engine) -> Option<&'static str> {
    engine
        .remote_measure_active()
        .then_some("rondetijdmeting bezig")
}
