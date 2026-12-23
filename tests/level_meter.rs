//! Level meter, "Bromfilter" and the other-version notice, on a real engine
//! with a simulated sound card.

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use localvoice::audio::sim::{Signal, SimBackend, SimDevice};
use localvoice::crypto::Identity;
use localvoice::engine::{Engine, EngineConfig, Meter};
use localvoice::protocol::{Beacon, Fingerprint, BEACON_PACKET_LEN, PROTOCOL_VERSION};

/// A steady sine on the microphone.
struct Sine {
    freq: f64,
    amp: f64,
}

impl Signal for Sine {
    fn generate(&mut self, start: u64, out: &mut [i16]) {
        for (i, s) in out.iter_mut().enumerate() {
            let t = (start + i as u64) as f64 / 48_000.0;
            *s = (self.amp * (std::f64::consts::TAU * self.freq * t).sin()) as i16;
        }
    }
}

fn engine(be: &SimBackend) -> Engine {
    let cfg = EngineConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        beacon_targets: vec![],
        advertise_port: None,
        paired_peer: None,
        volume: 1.0,
        sensitivity: 0.0,
    };
    Engine::start(cfg, Identity::generate().unwrap(), be).unwrap()
}

fn backend(freq: f64) -> SimBackend {
    let dev = |n| SimDevice::new(n, 480, 0.0);
    SimBackend::new(dev("mic"), dev("out"), Box::new(Sine { freq, amp: 8000.0 }))
}

/// Highest meter reading over `time` (read every 100 ms, like the app).
fn loudest(e: &Engine, time: Duration) -> Meter {
    let _ = e.take_meter();
    let t = Instant::now();
    let mut best = Meter::default();
    while t.elapsed() < time {
        std::thread::sleep(Duration::from_millis(100));
        let m = e.take_meter();
        if m.level_db > best.level_db {
            best = m;
        }
    }
    best
}

/// RMS level of a sine of amplitude 8000, dBFS.
fn sine_db() -> f32 {
    20.0 * (8000.0 / 32768.0 / std::f32::consts::SQRT_2).log10()
}

#[test]
fn meter_shows_the_mic_level_threshold_and_floor() {
    let be = backend(1000.0);
    let e = engine(&be);
    let m = loudest(&e, Duration::from_millis(1500));
    assert!(
        (m.level_db - sine_db()).abs() < 1.0,
        "level {} vs {}",
        m.level_db,
        sine_db()
    );
    assert!(
        m.threshold_db.is_finite() && m.threshold_db > -100.0,
        "{m:?}"
    );
    assert!(m.floor_db <= m.threshold_db, "{m:?}");
    e.stop();
}

#[test]
fn bromfilter_removes_rumble_but_not_voice() {
    // 40 Hz rumble: -14 dB with the filter on.
    let be = backend(40.0);
    let e = engine(&be);
    let off = loudest(&e, Duration::from_millis(800)).level_db;
    e.set_high_pass(true);
    std::thread::sleep(Duration::from_millis(200));
    let on = loudest(&e, Duration::from_millis(800)).level_db;
    assert!(off - on > 10.0, "40 Hz: off {off:.1} dB, on {on:.1} dB");
    e.stop();

    // 1 kHz (voice band): unchanged.
    let be = backend(1000.0);
    let e = engine(&be);
    e.set_high_pass(true);
    let on = loudest(&e, Duration::from_millis(800)).level_db;
    assert!(
        (on - sine_db()).abs() < 1.0,
        "1 kHz with filter: {on:.1} dB"
    );
    e.stop();
}

#[test]
fn beacon_of_another_version_is_reported() {
    let be = backend(1000.0);
    let e = engine(&be);
    assert_eq!(e.version_mismatch(), None);
    let mut pkt = [0u8; BEACON_PACKET_LEN];
    Beacon {
        fingerprint: Fingerprint([7; 8]),
        pairing_open: false,
        port: 47_820,
    }
    .encode(&mut pkt);
    // Our own version: nothing to report.
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    tx.send_to(&pkt, e.local_addr).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(e.version_mismatch(), None);
    // The same beacon from a build with protocol 1.
    pkt[0] = 1;
    tx.send_to(&pkt, e.local_addr).unwrap();
    let t = Instant::now();
    while e.version_mismatch().is_none() && t.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(e.version_mismatch(), Some(1));
    assert_ne!(PROTOCOL_VERSION, 1);
    e.stop();
}

/// Loudest 100 ms of what the headset played during `time`, dBFS.
fn heard(be: &SimBackend, time: Duration) -> f32 {
    let from = be.recording.lock().unwrap().samples.len();
    std::thread::sleep(time);
    let rec = be.recording.lock().unwrap();
    rec.samples[from..]
        .chunks(4800)
        .map(|c| c.iter().map(|s| (*s as f32 / 32768.0).powi(2)).sum::<f32>() / c.len() as f32)
        .fold(-120.0, |best, p| best.max(10.0 * p.max(1e-12).log10()))
}

/// "Hoor jezelf": our own mic comes back in our own headset, also when
/// muted and without the other PC, and stops by itself.
#[test]
fn hear_yourself_and_stop() {
    // Tones with pauses: a steady tone would be learned as noise.
    let voice = localvoice::harness::GatedSine::default();
    let dev = |n| SimDevice::new(n, 480, 0.0);
    let be = SimBackend::new(dev("mic"), dev("out"), Box::new(voice));
    let e = engine(&be);
    e.set_muted(true);
    std::thread::sleep(Duration::from_millis(700));
    assert!(heard(&be, Duration::from_millis(400)) < -100.0, "not asked");
    e.hear_self(Duration::from_millis(1200));
    assert!(e.hearing_self());
    let level = heard(&be, Duration::from_millis(1000));
    assert!(level > -30.0, "{level}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!e.hearing_self());
    assert!(heard(&be, Duration::from_millis(400)) < -100.0, "stopped");
    e.stop();
}
